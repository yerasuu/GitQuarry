//! `scripts/deploy/deploy.sh` end to end on one machine: signed releases
//! made with throwaway keys, two real `gitquarry` processes as the colours
//! on one local `files` bucket, and a `socat` switch standing in for the
//! proxy. The runtime adapter here starts plain processes; the compose and
//! Traefik one (`runtime-compose.sh`) has its own tests in
//! `runtime_compose.rs`. With modules, a
//! colour's tracker is a fake that answers core's health probe, on ports of
//! its own since plain processes share one network namespace.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::config::Config;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::migrations::{CURRENT_DATA_VERSION, STREAM_READER_FLOOR};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::module_process::free_port;
use gitquarry_test_support::{PASSWORD, Work};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const PASSPHRASE: &str = "hunter2";
const WRONG_PASSPHRASE: &str = "wrong-passphrase-6d1f";
const TRACKER_TOKEN: &str = "0123456789abcdef0123456789abcdef";
const REPO: &str = "alice/canary";
const SCRIPTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/deploy");
const BASE_IMAGE: &str = "rust@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The old release, a good one, one whose `/_readyz` never passes (a
/// configured tracker that is not running) and a stop-the-world one.
const RELEASES: [(&str, &str); 4] = [
    ("v1.0.0", "rolling"),
    ("v1.1.0", "rolling"),
    ("v1.2.0", "rolling"),
    ("v1.3.0", "stop-the-world"),
];
const BROKEN: &str = "v1.2.0";

/// How long the deploy waits for a colour that does get ready: only a
/// ceiling, for a machine under any load.
const READY_TIMEOUT_SECS: u32 = 300;
/// The same for `BROKEN`, which waits it out in full. The runtime adapter
/// has already waited for the server to answer, so only a few probes are due.
const BROKEN_READY_TIMEOUT_SECS: u32 = 20;

/// Serves `/_readyz` on a colour's ports through the binary under test; the
/// adapter is the operator's contract (docs/deploy-bluegreen.md) with plain
/// processes, and `flip` points the socat switch at a colour. With
/// `RUNTIME_MODULES` set, each colour's core gets its own `[tracker]` ports
/// and a fake tracker (`fake-module.sh` behind socat) on its module port;
/// starting one while the other colour's still runs is recorded in
/// `overlap`, which no deploy may ever write.
const RUNTIME: &str = r#"#!/bin/sh
set -eu
R=$RUNTIME_ROOT
printf '%s\n' "$*" >>"$R/calls"
verb=$1
shift
ports() {
    case "$1" in
    blue) W=$RUNTIME_BLUE_WEB_PORT S=$RUNTIME_BLUE_SSH_PORT I=${RUNTIME_BLUE_INTERNAL_PORT:-} M=${RUNTIME_BLUE_MODULE_PORT:-} ;;
    green) W=$RUNTIME_GREEN_WEB_PORT S=$RUNTIME_GREEN_SSH_PORT I=${RUNTIME_GREEN_INTERNAL_PORT:-} M=${RUNTIME_GREEN_MODULE_PORT:-} ;;
    *) exit 2 ;;
    esac
}
alive() { [ -f "$1" ] && kill -0 "$(cat "$1")" 2>/dev/null; }
stop_pid() {
    [ -f "$1" ] || return 0
    pid=$(cat "$1")
    if kill -TERM "$pid" 2>/dev/null; then
        i=0
        while kill -0 "$pid" 2>/dev/null; do
            i=$((i + 1))
            if [ "$i" -gt 600 ]; then
                kill -KILL "$pid"
                break
            fi
            sleep 0.1
        done
    fi
    rm -f "${1:?}"
}
start_modules() {
    [ -n "${RUNTIME_MODULES:-}" ] || return 0
    alive "$R/$1/tracker.pid" && return 0
    if [ "$1" = blue ]; then other=green; else other=blue; fi
    if alive "$R/$other/tracker.pid"; then
        printf '%s on %s while %s runs\n' "$1" "$2" "$other" >>"$R/overlap"
    fi
    ports "$1"
    mkdir -p "$R/$1"
    setsid socat "TCP-LISTEN:$M,bind=127.0.0.1,fork,reuseaddr" "EXEC:$R/fake-module.sh $2" \
        </dev/null >/dev/null 2>&1 &
    echo $! >"$R/$1/tracker.pid"
}
case "$verb" in
install)
    mkdir -p "$R/releases/$1"
    cp "$2"/* "$R/releases/$1/"
    chmod 755 "$R/releases/$1/gitquarry"
    ;;
start)
    ports "$1"
    mkdir -p "$R/$1"
    if [ -n "${RUNTIME_MODULES:-}" ]; then
        GITQUARRY__TRACKER__INTERNAL_BIND=127.0.0.1:$I
        GITQUARRY__TRACKER__TRACKER_URL=http://127.0.0.1:$M
        export GITQUARRY__TRACKER__INTERNAL_BIND GITQUARRY__TRACKER__TRACKER_URL
    fi
    XDG_CACHE_HOME="$R/$1/cache" XDG_DATA_HOME="$R/data" GITQUARRY_CONFIG="$RUNTIME_CONFIG" \
        setsid "$R/releases/$2/gitquarry" --web-bind "127.0.0.1:$W" --ssh-bind "127.0.0.1:$S" \
        --mirrors-dir "$R/$1/mirrors" --shutdown-unready 1 --shutdown-grace 20 \
        </dev/null >>"$R/$1/server.log" 2>&1 &
    echo $! >"$R/$1/pid"
    start_modules "$1" "$2"
    # Until it answers at all, so that the deploy's READY_TIMEOUT is spent on
    # its readiness and not on its start, which derives a key and is slow.
    while alive "$R/$1/pid" && ! curl -s --max-time 10 -o /dev/null "http://127.0.0.1:$W/_healthz"; do
        sleep 0.2
    done
    ;;
stop)
    [ -z "${RUNTIME_MODULES:-}" ] || stop_pid "$R/$1/tracker.pid"
    stop_pid "$R/$1/pid"
    ;;
stop-modules)
    [ -z "${RUNTIME_MODULES:-}" ] || stop_pid "$R/$1/tracker.pid"
    ;;
start-modules)
    start_modules "$1" "$2"
    ;;
flip)
    ports "$1"
    printf '%s\n' "$W" >"$R/front/web.tmp"
    mv -f "$R/front/web.tmp" "$R/front/web"
    printf '%s\n' "$S" >"$R/front/ssh.tmp"
    mv -f "$R/front/ssh.tmp" "$R/front/ssh"
    ;;
run)
    tag=$2
    shift 2
    GITQUARRY_CONFIG="$RUNTIME_CONFIG" exec "$R/releases/$tag/gitquarry" "$@"
    ;;
*) exit 2 ;;
esac
"#;

/// The fake tracker behind one socat connection: reads the request head,
/// answers 200, or 503 for the release that is broken.
const FAKE_MODULE: &str = r#"#!/bin/sh
cr=$(printf '\r')
while IFS= read -r line; do
    [ -n "${line%"$cr"}" ] || break
done
if [ "$1" = __BROKEN__ ]; then status='503 Service Unavailable'; else status='200 OK'; fi
printf 'HTTP/1.1 %s\r\nContent-Length: 0\r\nConnection: close\r\n\r\n' "$status"
"#;

/// What the bucket and `gitquarry.toml` hold besides the canary repo.
#[derive(Clone, Copy, PartialEq)]
enum Instance {
    Plain,
    /// An unlisted repo, which raises the bucket's reader floor to 3.
    Unlisted,
    /// A `[tracker]` section, served per colour by the fake tracker;
    /// `BROKEN`'s answers 503.
    Tracker,
}

fn tools_available() -> bool {
    [
        ("ssh", "-V"),
        ("ssh-keygen", "-V"),
        ("ssh-keyscan", "-V"),
        ("git", "--version"),
        ("curl", "--version"),
        ("socat", "-V"),
        ("setsid", "--version"),
        ("timeout", "--version"),
        ("sh", "-c"),
    ]
    .iter()
    .all(|(tool, arg)| Command::new(tool).arg(arg).output().is_ok())
}

fn write_exec(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Runs a tool with the temp dir as `HOME` and no git config or ssh agent.
fn command(home: &Path, program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("SSH_ORIGINAL_COMMAND")
        .stdin(Stdio::null());
    cmd
}

fn ok(mut cmd: Command) -> String {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn keygen(home: &Path, path: &Path) -> String {
    let mut cmd = command(home, "ssh-keygen");
    cmd.args(["-q", "-t", "ed25519", "-N", "", "-C", "test", "-f"])
        .arg(path);
    ok(cmd);
    std::fs::read_to_string(path.with_extension("pub")).unwrap()
}

struct Run {
    code: Option<i32>,
    text: String,
}

struct Ports {
    blue_web: u16,
    blue_ssh: u16,
    green_web: u16,
    green_ssh: u16,
    front_web: u16,
    front_ssh: u16,
    blue_internal: u16,
    blue_module: u16,
    green_internal: u16,
    green_module: u16,
}

/// Everything one deploy needs, in its own temp dir: the bucket with a
/// canary repo, a signed git repo and release store, the adapter, the
/// switch and the deploy config. Kills every process it started on drop.
struct Fixture {
    dir: tempfile::TempDir,
    ports: Ports,
    switch: Vec<Child>,
    instance: Instance,
}

impl Fixture {
    async fn new(instance: Instance) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports {
            blue_web: free_port(),
            blue_ssh: free_port(),
            green_web: free_port(),
            green_ssh: free_port(),
            front_web: free_port(),
            front_ssh: free_port(),
            blue_internal: free_port(),
            blue_module: free_port(),
            green_internal: free_port(),
            green_module: free_port(),
        };
        let mut fixture = Fixture {
            dir,
            ports,
            switch: Vec::new(),
            instance,
        };
        let root = fixture.root().to_path_buf();
        for sub in ["rt", "rt/front", "store", "state"] {
            std::fs::create_dir(root.join(sub)).unwrap();
        }
        let key_pub = keygen(&root, &root.join("canary_key"));
        seed(&root, &key_pub, instance).await;
        fixture.make_releases();
        write_exec(&root.join("runtime.sh"), RUNTIME);
        write_exec(
            &root.join("rt/fake-module.sh"),
            &FAKE_MODULE.replace("__BROKEN__", BROKEN),
        );
        write_exec(
            &root.join("fetch.sh"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >>{}/fetched\ncp {}/store/\"$1\"/* \"$2\"/\n",
                root.display(),
                root.display()
            ),
        );
        write_exec(
            &root.join("audit.sh"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >>{}/audit\n", root.display()),
        );
        fixture.write_config();
        fixture.start_switch();
        fixture
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn git(&self, args: &[&str]) -> String {
        let mut cmd = command(self.root(), "git");
        cmd.current_dir(self.root().join("repo"))
            .args(["-c", "user.name=release", "-c", "user.email=release@invalid"])
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args);
        ok(cmd)
    }

    /// One signed tag per release, each commit carrying its
    /// `tag-changelog/vX.Y.Z.md`, and a release dir per tag in the store
    /// made by `make-provenance.sh` and signed by `sign-release.sh`. Each
    /// release's `gitquarry` is a wrapper that execs the binary under test.
    fn make_releases(&self) {
        let root = self.root();
        let owner = root.join("owner");
        let owner_pub = keygen(root, &owner);
        let mut parts = owner_pub.split_whitespace();
        let (kind, key) = (parts.next().unwrap(), parts.next().unwrap());
        std::fs::write(
            root.join("release-signers"),
            format!("owner@test namespaces=\"git,gitquarry-release-v*\" {kind} {key}\n"),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("repo/tag-changelog")).unwrap();
        self.git(&["init", "-q"]);
        let binary = env!("CARGO_BIN_EXE_gitquarry");
        for (tag, compat) in RELEASES {
            std::fs::write(root.join("repo/Cargo.lock"), tag).unwrap();
            std::fs::write(
                root.join(format!("repo/tag-changelog/{tag}.md")),
                format!("# {tag}\n\ncompat: {compat}\n\nTest release.\n"),
            )
            .unwrap();
            self.git(&["add", "."]);
            self.git(&["commit", "-q", "-m", tag]);
            let signing_key = format!("user.signingkey={}", owner.display());
            self.git(&["-c", "gpg.format=ssh", "-c", &signing_key, "tag", "-s", "-m", tag, tag]);

            let release = root.join("store").join(tag);
            std::fs::create_dir(&release).unwrap();
            let wrapper = if tag == BROKEN {
                format!(
                    "#!/bin/sh\nGITQUARRY_CONFIG={}\nexport GITQUARRY_CONFIG\nexec {binary} \"$@\"\n",
                    root.join("broken.toml").display()
                )
            } else {
                format!("#!/bin/sh\nexec {binary} \"$@\"\n")
            };
            write_exec(&release.join("gitquarry"), &wrapper);
            let mut cmd = command(root, "sh");
            cmd.arg(format!("{SCRIPTS}/make-provenance.sh"))
                .args(["--tag", tag, "--base-image", BASE_IMAGE, "--rustc", "rustc 1.98.0"])
                .arg("--repo")
                .arg(root.join("repo"))
                .arg("--out")
                .arg(release.join("provenance.txt"));
            ok(cmd);
            let mut cmd = command(root, "sh");
            cmd.arg(format!("{SCRIPTS}/sign-release.sh"))
                .arg("--release-dir")
                .arg(&release)
                .args(["--tag", tag])
                .arg("--repo")
                .arg(root.join("repo"))
                .arg("--key")
                .arg(&owner)
                .arg("--signers")
                .arg(root.join("release-signers"));
            ok(cmd);
        }
    }

    fn write_config(&self) {
        let root = self.root();
        let p = &self.ports;
        let text = format!(
            "# deploy.sh test config\n\
             STATE_DIR={root}/state\n\
             RUNTIME={root}/runtime.sh\n\
             FETCH={root}/fetch.sh\n\
             RELEASE_REPO={root}/repo\n\
             SIGNERS={root}/release-signers\n\
             BLUE_WEB=http://127.0.0.1:{}\n\
             BLUE_SSH=127.0.0.1:{}\n\
             GREEN_WEB=http://127.0.0.1:{}\n\
             GREEN_SSH=127.0.0.1:{}\n\
             READY_TIMEOUT={READY_TIMEOUT_SECS}\n\
             WATCH_INTERVAL=1\n\
             WATCH_FAILURES=2\n\
             STOP_TIMEOUT=120\n\
             RUNTIME_TIMEOUT=600\n\
             SMOKE_REPO={REPO}\n\
             SMOKE_TIMEOUT=300\n\
             SMOKE_SSH_KEY={root}/canary_key\n\
             SMOKE_HTTP_USER=canary\n\
             SMOKE_HTTP_PASSWORD={PASSWORD}\n\
             AUDIT_CMD={root}/audit.sh\n\
             RUNTIME_ROOT={root}/rt\n\
             RUNTIME_CONFIG={root}/gitquarry.toml\n\
             RUNTIME_BLUE_WEB_PORT={}\n\
             RUNTIME_BLUE_SSH_PORT={}\n\
             RUNTIME_GREEN_WEB_PORT={}\n\
             RUNTIME_GREEN_SSH_PORT={}\n\
             RUNTIME_BLUE_INTERNAL_PORT={}\n\
             RUNTIME_BLUE_MODULE_PORT={}\n\
             RUNTIME_GREEN_INTERNAL_PORT={}\n\
             RUNTIME_GREEN_MODULE_PORT={}\n\
             RUNTIME_MODULES={}\n",
            p.blue_web,
            p.blue_ssh,
            p.green_web,
            p.green_ssh,
            p.blue_web,
            p.blue_ssh,
            p.green_web,
            p.green_ssh,
            p.blue_internal,
            p.blue_module,
            p.green_internal,
            p.green_module,
            self.modules(),
            root = root.display(),
        );
        let conf = root.join("deploy.conf");
        std::fs::write(&conf, text).unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// The proxy stand-in: every new connection to a front port goes to
    /// whatever port `rt/front/{web,ssh}` names at that moment, so a flip
    /// never closes a listener.
    fn start_switch(&mut self) {
        let root = self.root().to_path_buf();
        for (name, port) in [("web", self.ports.front_web), ("ssh", self.ports.front_ssh)] {
            let script = root.join(format!("front-{name}.sh"));
            write_exec(
                &script,
                &format!(
                    "#!/bin/sh\nexec socat STDIO TCP:127.0.0.1:$(cat {}/rt/front/{name})\n",
                    root.display()
                ),
            );
            let child = Command::new("socat")
                .arg(format!("TCP-LISTEN:{port},bind=127.0.0.1,fork,reuseaddr"))
                .arg(format!("EXEC:{}", script.display()))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            self.switch.push(child);
        }
    }

    fn modules(&self) -> &'static str {
        if self.instance == Instance::Tracker {
            "tracker"
        } else {
            ""
        }
    }

    fn runtime(&self, args: &[&str]) {
        let root = self.root();
        let p = &self.ports;
        let mut cmd = command(root, "sh");
        cmd.arg(root.join("runtime.sh"))
            .args(args)
            .env("RUNTIME_ROOT", root.join("rt"))
            .env("RUNTIME_CONFIG", root.join("gitquarry.toml"))
            .env("RUNTIME_BLUE_WEB_PORT", p.blue_web.to_string())
            .env("RUNTIME_BLUE_SSH_PORT", p.blue_ssh.to_string())
            .env("RUNTIME_GREEN_WEB_PORT", p.green_web.to_string())
            .env("RUNTIME_GREEN_SSH_PORT", p.green_ssh.to_string())
            .env("RUNTIME_BLUE_INTERNAL_PORT", p.blue_internal.to_string())
            .env("RUNTIME_BLUE_MODULE_PORT", p.blue_module.to_string())
            .env("RUNTIME_GREEN_INTERNAL_PORT", p.green_internal.to_string())
            .env("RUNTIME_GREEN_MODULE_PORT", p.green_module.to_string())
            .env("RUNTIME_MODULES", self.modules());
        ok(cmd);
    }

    /// What the operator does once by hand (docs/deploy-bluegreen.md):
    /// blue serves v1.0.0 and the state says so.
    fn bootstrap(&self) {
        let release = self.root().join("store/v1.0.0");
        self.runtime(&["install", "v1.0.0", release.to_str().unwrap()]);
        self.runtime(&["start", "blue", "v1.0.0"]);
        assert!(self.wait_ready(self.ports.blue_web), "blue never got ready");
        self.runtime(&["flip", "blue"]);
        std::fs::write(self.root().join("state/active"), "blue\n").unwrap();
        std::fs::write(self.root().join("state/blue.tag"), "v1.0.0\n").unwrap();
        std::fs::remove_file(self.root().join("rt/calls")).unwrap();
    }

    fn ready(&self, port: u16) -> bool {
        Command::new("curl")
            .args(["-sf", "--max-time", "10", "-o", "/dev/null"])
            .arg(format!("http://127.0.0.1:{port}/_readyz"))
            .status()
            .is_ok_and(|s| s.success())
    }

    fn wait_ready(&self, port: u16) -> bool {
        let deadline = Instant::now() + Duration::from_secs(300);
        while Instant::now() < deadline {
            if self.ready(port) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        false
    }

    fn deploy_command(&self, args: &[&str]) -> Command {
        let mut cmd = command(self.root(), "sh");
        cmd.arg(format!("{SCRIPTS}/deploy.sh"))
            .arg("--config")
            .arg(self.root().join("deploy.conf"))
            .args(args);
        cmd
    }

    fn deploy(&self, args: &[&str]) -> Run {
        finish(self.deploy_command(args).output().unwrap())
    }

    fn edit_config(&self, from: &str, to: &str) {
        let conf = self.root().join("deploy.conf");
        let text = read(&conf);
        assert!(text.contains(from), "no {from:?} in deploy.conf");
        std::fs::write(&conf, text.replace(from, to)).unwrap();
    }

    fn deploy_broken(&self) -> Run {
        self.edit_config(
            &format!("READY_TIMEOUT={READY_TIMEOUT_SECS}\n"),
            &format!("READY_TIMEOUT={BROKEN_READY_TIMEOUT_SECS}\n"),
        );
        self.deploy(&["--tag", BROKEN])
    }

    fn state(&self, name: &str) -> String {
        read(&self.root().join("state").join(name)).trim().to_owned()
    }

    fn calls(&self) -> String {
        read(&self.root().join("rt/calls"))
    }

    fn pid(&self, colour: &str) -> Option<i32> {
        read(&self.root().join(format!("rt/{colour}/pid"))).trim().parse().ok()
    }

    fn module_pid(&self, colour: &str) -> Option<i32> {
        read(&self.root().join(format!("rt/{colour}/tracker.pid")))
            .trim()
            .parse()
            .ok()
    }

    /// One line for each time a colour's tracker started while the other's
    /// still ran.
    fn overlap(&self) -> String {
        read(&self.root().join("rt/overlap"))
    }

    fn front_web(&self) -> String {
        read(&self.root().join("rt/front/web")).trim().to_owned()
    }

    /// The bucket's deploy entries as `(action, target, detail)`, oldest
    /// first. The `files` engine lets this open it next to a serving colour.
    async fn deploy_entries(&self) -> Vec<(String, String, String)> {
        let config = Config::load_from(&self.root().join("gitquarry.toml")).unwrap();
        let backend = gitquarry_core::storage::build_backend(config.bucket("main").unwrap())
            .unwrap()
            .backend;
        let cipher = bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
            .await
            .unwrap();
        gitquarry_core::storage::audit::list_recent(&backend, &cipher)
            .await
            .unwrap()
            .into_iter()
            .rev()
            .filter(|e| e.action.starts_with("server."))
            .map(|e| (e.action, e.target, e.detail.unwrap_or_default()))
            .collect()
    }

    /// The sha256 of `tag`'s signed sums list, as `deploy.sh` records it.
    fn digest(&self, tag: &str) -> String {
        let mut cmd = command(self.root(), "sha256sum");
        cmd.arg(self.root().join("store").join(tag).join("SHA256SUMS"));
        format!("sha256:{}", ok(cmd).split(' ').next().unwrap())
    }

    /// The password and the canary key's body never reach the output.
    fn assert_no_secret(&self, run: &Run) {
        assert!(!run.text.contains(PASSWORD), "password leaked:\n{}", run.text);
        for line in read(&self.root().join("canary_key")).lines() {
            if !line.starts_with("-----") {
                assert!(!run.text.contains(line), "private key leaked:\n{}", run.text);
            }
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for colour in ["blue", "green"] {
            for pid in [self.pid(colour), self.module_pid(colour)].into_iter().flatten() {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .stderr(Stdio::null())
                    .status();
            }
        }
        for child in &mut self.switch {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn finish(out: std::process::Output) -> Run {
    Run {
        code: out.status.code(),
        text: format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    }
}

/// A `files` bucket holding
/// `alice/canary` with a `main` branch and `canary` as its Developer, as
/// smoke.sh needs, plus what `instance` asks for. `broken.toml` is the same
/// config plus a tracker that is not running; with `Instance::Tracker` it
/// is the same config, and the fake tracker is what fails.
async fn seed(root: &Path, key_pub: &str, instance: Instance) {
    let bucket = root.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config_path = root.join("gitquarry.toml");
    let config = format!(
        "[buckets.main]\ndriver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
        bucket.to_string_lossy()
    );
    let tracker = format!(
        "\n[tracker]\ninternal_bind = \"127.0.0.1:{}\"\ninternal_token = {TRACKER_TOKEN:?}\ntracker_url = \"http://127.0.0.1:{}\"\n",
        free_port(),
        free_port()
    );
    let with_tracker = format!("{config}{tracker}");
    let config = if instance == Instance::Tracker {
        &with_tracker
    } else {
        &config
    };
    gitquarry_test_support::private_file::write_private(&config_path, config).unwrap();
    gitquarry_test_support::private_file::write_private(root.join("broken.toml"), &with_tracker).unwrap();
    let config = Config::load_from(&config_path).unwrap();
    let backend = gitquarry_core::storage::build_backend(config.bucket("main").unwrap())
        .unwrap()
        .backend;
    let cipher = Arc::new(
        bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
            .await
            .unwrap(),
    );
    let ctx = AppContext {
        bucket: "main".to_string(),
        config_path,
        exe_path: env!("CARGO_BIN_EXE_gitquarry").into(),
        backend,
        cipher,
        ..gitquarry_test_support::ctx(root)
    };
    gitquarry_test_support::user(&ctx, "alice", true).await;
    gitquarry_test_support::user(&ctx, "canary", false).await;
    let locale = gitquarry_i18n::Locale::En;
    let _ = gitquarry_core::auth::domain::user::add_pubkey(&ctx, "canary", key_pub.trim(), locale)
        .await
        .unwrap();
    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&ctx, "alice")
        .await
        .unwrap();
    let repo = gitquarry_core::domain::repo::create(&ctx, REPO, None, owner.clone(), None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("README", "canary\n")], "seed").await;
    work.push(&repo, "refs/heads/main").await;
    let _ =
        gitquarry_core::auth::domain::user::set_repo_perm(&ctx, "canary", REPO, Some(Permission::Developer), locale)
            .await
            .unwrap();
    if instance == Instance::Unlisted {
        gitquarry_core::domain::repo::create(&ctx, "alice/hidden", None, owner, None, Visibility::Unlisted)
            .await
            .unwrap()
            .unwrap();
    }
}

/// `git ls-remote` over the switch's ssh and HTTP ports in a loop until
/// stopped; counts what worked and keeps the first failure.
struct Traffic {
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<(u32, u32, Vec<String>)>,
}

impl Traffic {
    fn start(fixture: &Fixture) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let home = fixture.root().to_path_buf();
        let ssh_url = format!("ssh://git@127.0.0.1:{}/{REPO}", fixture.ports.front_ssh);
        let http_url = format!("http://127.0.0.1:{}/{REPO}", fixture.ports.front_web);
        let askpass = home.join("askpass.sh");
        write_exec(
            &askpass,
            "#!/bin/sh\ncase \"$1\" in\nUsername*) echo canary ;;\n*) printf '%s\\n' \"$TRAFFIC_PASSWORD\" ;;\nesac\n",
        );
        let ssh_command = format!(
            "ssh -F /dev/null -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes",
            home.join("canary_key").display()
        );
        let handle = std::thread::spawn(move || {
            let (mut ssh_ok, mut http_ok, mut failures) = (0, 0, Vec::new());
            while !flag.load(Ordering::Acquire) {
                for (url, counter) in [(&ssh_url, &mut ssh_ok), (&http_url, &mut http_ok)] {
                    let mut cmd = command(&home, "timeout");
                    cmd.args(["300", "git", "ls-remote", "--heads", url])
                        .env("GIT_SSH_COMMAND", &ssh_command)
                        .env("GIT_ASKPASS", &askpass)
                        .env("TRAFFIC_PASSWORD", PASSWORD)
                        .env("GIT_TERMINAL_PROMPT", "0");
                    let out = cmd.output().unwrap();
                    if out.status.success() && String::from_utf8_lossy(&out.stdout).contains("refs/heads/main") {
                        *counter += 1;
                    } else {
                        failures.push(String::from_utf8_lossy(&out.stderr).into_owned());
                    }
                }
            }
            (ssh_ok, http_ok, failures)
        });
        Traffic { stop, handle }
    }

    fn finish(self) -> (u32, u32, Vec<String>) {
        self.stop.store(true, Ordering::Release);
        self.handle.join().unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_good_release_takes_over_with_no_refused_connection() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Plain).await;
    f.bootstrap();
    let blue_pid = f.pid("blue").unwrap();
    let traffic = Traffic::start(&f);
    std::thread::sleep(Duration::from_secs(1));

    let run = f.deploy(&["--tag", "v1.1.0", "--watch-minutes", "0", "--approved-by", "alice_b"]);
    std::thread::sleep(Duration::from_secs(1));
    let (ssh_ok, http_ok, failures) = traffic.finish();

    assert_eq!(run.code, Some(0), "{}", run.text);
    assert!(
        run.text.contains("result=ok exit=0 tag=v1.1.0 active=green"),
        "{}",
        run.text
    );
    assert!(run.text.contains("PASS push-canary"), "{}", run.text);
    assert!(run.text.contains("deploy: config check passed"), "{}", run.text);
    assert!(
        failures.is_empty(),
        "{} failed git calls, first: {}",
        failures.len(),
        failures[0]
    );
    assert!(ssh_ok > 2 && http_ok > 2, "ssh {ssh_ok}, http {http_ok}");
    f.assert_no_secret(&run);

    assert_eq!(f.state("active"), "green");
    assert_eq!(f.state("green.tag"), "v1.1.0");
    assert_eq!(f.state("revisions/v1.1.0"), CURRENT_DATA_VERSION.to_string());
    assert_eq!(f.front_web(), f.ports.green_web.to_string());
    assert!(f.wait_ready(f.ports.green_web));
    assert!(!f.ready(f.ports.blue_web), "blue still serves");
    let gone = !Command::new("kill")
        .args(["-0", &blue_pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(gone, "blue's process is still alive");
    assert!(
        f.root().join("rt/releases/v1.0.0/gitquarry").exists(),
        "the previous release was not kept"
    );
    let calls = f.calls();
    let check = calls.find("run green v1.1.0 config check").unwrap();
    let migrate = calls.find("run green v1.1.0 migrate").unwrap();
    assert!(check < migrate, "the config check ran after migrate: {calls}");
    let order: Vec<&str> = calls.lines().map(|l| l.split(' ').next().unwrap()).collect();
    let flip = calls.lines().position(|l| l == "flip green").unwrap();
    let stop_blue = calls.lines().position(|l| l == "stop blue").unwrap();
    assert!(flip < stop_blue, "blue stopped before the flip: {order:?}");
    let audit = read(&f.root().join("audit"));
    for event in [
        "start tag=v1.1.0",
        "verified tag=v1.1.0",
        "flipped to=green",
        "finish code=0",
    ] {
        assert!(audit.contains(event), "missing {event:?} in:\n{audit}");
    }
    let detail = format!(
        "result=ok previous=v1.0.0 digest={} approved_by=alice_b",
        f.digest("v1.1.0")
    );
    assert_eq!(
        f.deploy_entries().await,
        [("server.deploy".into(), "v1.1.0".into(), detail)],
        "{}",
        run.text
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_that_never_gets_ready_is_stopped_before_the_flip() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Plain).await;
    f.bootstrap();
    // With the key there and empty, the config check would already refuse the
    // broken release's `[tracker]`.
    f.edit_config("RUNTIME_MODULES=\n", "");

    let run = f.deploy_broken();

    assert_eq!(run.code, Some(1), "{}", run.text);
    assert!(
        run.text
            .contains("warning: gitquarry.toml enables tracker and deploy.conf has no RUNTIME_MODULES"),
        "{}",
        run.text
    );
    assert!(run.text.contains("green never became ready"), "{}", run.text);
    assert!(run.text.contains("503 not ready: module:tracker"), "{}", run.text);
    assert!(run.text.contains("green stopped, blue kept serving"), "{}", run.text);
    assert_eq!(f.state("active"), "blue");
    assert_eq!(f.front_web(), f.ports.blue_web.to_string());
    assert!(f.wait_ready(f.ports.blue_web), "blue stopped serving");
    assert!(f.pid("green").is_none(), "green still runs");
    let calls = f.calls();
    assert!(!calls.contains("flip") && !calls.contains("stop blue"), "{calls}");
    let detail = format!("result=gate-failed previous=v1.0.0 digest={}", f.digest(BROKEN));
    assert_eq!(
        f.deploy_entries().await,
        [("server.deploy".into(), BROKEN.into(), detail)],
        "{}",
        run.text
    );
}

/// The new release's `gitquarry config check` gates the deploy: here the
/// config no longer opens the bucket (blue read the good one at its start),
/// and the deploy stops before `migrate` or any start, naming neither
/// passphrase.
#[tokio::test(flavor = "multi_thread")]
async fn a_config_that_fails_the_check_stops_the_deploy_before_any_start() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Plain).await;
    f.bootstrap();
    let config = f.root().join("gitquarry.toml");
    let wrong = read(&config).replace(PASSPHRASE, WRONG_PASSPHRASE);
    gitquarry_test_support::private_file::write_private(&config, wrong).unwrap();

    let run = f.deploy(&["--tag", "v1.1.0"]);

    assert_eq!(run.code, Some(1), "{}", run.text);
    assert!(run.text.contains("fail bucket main:"), "{}", run.text);
    assert!(
        run.text
            .contains("gate failed: gitquarry config check of v1.1.0 failed; blue untouched"),
        "{}",
        run.text
    );
    assert!(
        !run.text.contains(PASSPHRASE) && !run.text.contains(WRONG_PASSPHRASE),
        "a passphrase leaked:\n{}",
        run.text
    );
    f.assert_no_secret(&run);
    let calls = f.calls();
    assert!(calls.contains("run green v1.1.0 config check"), "{calls}");
    assert!(
        !calls.contains("start") && !calls.contains("stop") && !calls.contains(" migrate"),
        "{calls}"
    );
    assert_eq!(f.state("active"), "blue");
    assert!(f.wait_ready(f.ports.blue_web), "blue stopped serving");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_enabled_module_missing_from_runtime_modules_stops_the_deploy_before_any_start() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Tracker).await;
    f.bootstrap();
    f.edit_config("RUNTIME_MODULES=tracker\n", "RUNTIME_MODULES=artifacts\n");

    let run = f.deploy(&["--tag", "v1.1.0"]);

    assert_eq!(run.code, Some(1), "{}", run.text);
    assert!(
        run.text
            .contains("RUNTIME_MODULES in deploy.conf leaves out: tracker; blue untouched"),
        "{}",
        run.text
    );
    assert!(
        run.text
            .contains("lists modules gitquarry.toml does not enable: artifacts"),
        "{}",
        run.text
    );
    assert!(!run.text.contains(TRACKER_TOKEN), "the token leaked:\n{}", run.text);
    f.assert_no_secret(&run);
    let calls = f.calls();
    assert!(!calls.contains("start") && !calls.contains("stop"), "{calls}");
    assert_eq!(f.state("active"), "blue");
    assert!(f.wait_ready(f.ports.blue_web), "blue stopped serving");
}

/// The tracker blue was bootstrapped with stands for one run outside the
/// adapter: the config points both colours at it, and the deploy, with no
/// `RUNTIME_MODULES`, must accept it and leave it running.
#[tokio::test(flavor = "multi_thread")]
async fn an_enabled_module_in_external_modules_is_not_required_of_the_adapter() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Tracker).await;
    f.bootstrap();
    f.edit_config(
        "RUNTIME_MODULES=tracker\n",
        "RUNTIME_MODULES=\nEXTERNAL_MODULES=tracker,artifacts\n",
    );
    // Blue has read its config already. Green's core takes it as written:
    // the running tracker's port, and an internal one blue does not hold.
    let config = f.root().join("gitquarry.toml");
    let moved: String = read(&config)
        .lines()
        .map(|line| match line.split_once(" = ") {
            Some(("internal_bind", _)) => format!("internal_bind = \"127.0.0.1:{}\"\n", f.ports.green_internal),
            Some(("tracker_url", _)) => format!("tracker_url = \"http://127.0.0.1:{}\"\n", f.ports.blue_module),
            _ => format!("{line}\n"),
        })
        .collect();
    gitquarry_test_support::private_file::write_private(&config, moved).unwrap();

    let run = f.deploy(&["--tag", "v1.1.0", "--watch-minutes", "0"]);

    assert_eq!(run.code, Some(0), "{}", run.text);
    assert!(
        run.text
            .contains("EXTERNAL_MODULES in deploy.conf lists modules gitquarry.toml does not enable: artifacts"),
        "{}",
        run.text
    );
    assert_eq!(f.state("active"), "green");
    assert!(f.module_pid("blue").is_some(), "the external tracker was stopped");
    assert!(f.module_pid("green").is_none(), "the adapter started a tracker");
}

/// Waits for the flip to green, then kills green, as a crash inside the
/// watch window.
fn kill_green_after_the_flip(f: &Fixture, deploy: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(600);
    while f.state("active") != "green" {
        assert!(
            deploy.try_wait().unwrap().is_none(),
            "deploy ended before the flip:\n{}",
            f.state("deploy.log")
        );
        assert!(Instant::now() < deadline, "no flip:\n{}", f.state("deploy.log"));
        std::thread::sleep(Duration::from_millis(100));
    }
    let pid = f.pid("green").unwrap();
    assert!(
        Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_inside_the_watch_window_rolls_back() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Plain).await;
    f.bootstrap();

    let mut deploy = f
        .deploy_command(&["--tag", "v1.1.0", "--watch-minutes", "2"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    kill_green_after_the_flip(&f, &mut deploy);
    let run = finish(deploy.wait_with_output().unwrap());

    assert_eq!(run.code, Some(3), "{}", run.text);
    assert!(
        run.text.contains("rolled back: green failed inside the watch window"),
        "{}",
        run.text
    );
    assert!(
        run.text.contains("result=rolled-back exit=3 tag=v1.1.0 active=blue"),
        "{}",
        run.text
    );
    f.assert_no_secret(&run);
    assert_eq!(f.state("active"), "blue");
    assert_eq!(f.state("blue.tag"), "v1.0.0");
    assert_eq!(f.front_web(), f.ports.blue_web.to_string());
    assert!(f.wait_ready(f.ports.blue_web), "blue is not back");
    let detail = format!("result=rolled-back previous=v1.0.0 digest={}", f.digest("v1.1.0"));
    assert_eq!(
        f.deploy_entries().await,
        [
            (
                "server.rollback".into(),
                "v1.0.0".into(),
                "result=ok previous=v1.1.0".into()
            ),
            ("server.deploy".into(), "v1.1.0".into(), detail),
        ],
        "{}",
        run.text
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_below_the_reader_floor_stops_for_a_human() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Unlisted).await;
    f.bootstrap();
    // As if blue ran a release from before the floor (0.6.1, revision 2)
    // on a bucket this one already pushed to.
    std::fs::create_dir(f.root().join("state/revisions")).unwrap();
    std::fs::write(f.root().join("state/revisions/v1.0.0"), "2\n").unwrap();

    let mut deploy = f
        .deploy_command(&["--tag", "v1.1.0", "--watch-minutes", "2"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    kill_green_after_the_flip(&f, &mut deploy);
    let run = finish(deploy.wait_with_output().unwrap());

    assert_eq!(run.code, Some(4), "{}", run.text);
    let floor = format!("bucket reader floor {STREAM_READER_FLOOR}");
    assert!(run.text.contains(&floor), "{}", run.text);
    let why = format!("the bucket's reader floor is {STREAM_READER_FLOOR}, above v1.0.0's data revision 2");
    assert!(run.text.contains(&why), "{}", run.text);
    assert!(run.text.contains("result=needs-human exit=4"), "{}", run.text);
    assert_eq!(f.state("active"), "green");
    let calls = f.calls();
    let after_flip = &calls[calls.find("flip green").unwrap()..];
    assert!(!after_flip.contains("start blue"), "{calls}");
    assert!(f.pid("blue").is_none(), "blue was restarted");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_the_world_release_needs_the_flag() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Plain).await;
    f.bootstrap();

    let run = f.deploy(&["--tag", "v1.3.0"]);
    assert_eq!(run.code, Some(1), "{}", run.text);
    assert!(run.text.contains("compat: stop-the-world"), "{}", run.text);
    assert!(run.text.contains("rerun with --stop-the-world"), "{}", run.text);
    let calls = f.calls();
    assert!(!calls.contains("start") && !calls.contains("stop"), "{calls}");
    assert_eq!(f.state("active"), "blue");
    assert!(f.wait_ready(f.ports.blue_web));
    assert!(
        calls.contains("run blue v1.0.0 record-deploy --action deploy --result gate-failed"),
        "the serving release did not record the refusal: {calls}"
    );

    let run = f.deploy(&["--tag", "v1.3.0", "--stop-the-world", "--watch-minutes", "0"]);
    assert_eq!(run.code, Some(0), "{}", run.text);
    assert_eq!(f.state("active"), "green");
    assert_eq!(f.state("green.tag"), "v1.3.0");
    let calls = f.calls();
    let stop_blue = calls.find("stop blue").unwrap();
    let start_green = calls.find("start green").unwrap();
    assert!(stop_blue < start_green, "{calls}");
    assert!(f.wait_ready(f.ports.green_web));
}

/// Every file under `dir` with its content, sorted.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                out.push((path, bytes));
            }
        }
    }
    out.sort();
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_prints_the_plan_and_touches_nothing() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Plain).await;
    f.bootstrap();
    let before = (snapshot(&f.root().join("state")), snapshot(&f.root().join("rt")));

    let run = f.deploy(&["--tag", "v1.1.0", "--dry-run"]);
    assert_eq!(run.code, Some(0), "{}", run.text);
    assert!(
        run.text
            .contains("plan for v1.1.0 (rolling), now serving blue on v1.0.0"),
        "{}",
        run.text
    );
    assert!(run.text.contains("start green on v1.1.0"), "{}", run.text);
    assert!(run.text.contains("stop blue's modules, if any"), "{}", run.text);
    f.assert_no_secret(&run);

    // The same through the restricted key's forced command.
    let mut cmd = f.deploy_command(&["--from-ssh"]);
    cmd.env("SSH_ORIGINAL_COMMAND", "--tag v1.1.0 --stop-the-world --dry-run");
    let run = finish(cmd.output().unwrap());
    assert_eq!(run.code, Some(0), "{}", run.text);
    assert!(run.text.contains("(stop-the-world)"), "{}", run.text);

    assert_eq!(
        (snapshot(&f.root().join("state")), snapshot(&f.root().join("rt"))),
        before
    );
    assert!(!f.root().join("fetched").exists(), "the dry run fetched");
    assert!(!f.root().join("audit").exists(), "the dry run called the audit hook");
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_arguments_exit_two_and_touch_nothing() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Plain).await;
    std::fs::write(f.root().join("state/active"), "blue\n").unwrap();
    std::fs::write(f.root().join("state/blue.tag"), "v1.0.0\n").unwrap();
    let before = snapshot(f.root());

    for args in [
        &[][..],
        &["--tag"],
        &["--tag", "v1.0"],
        &["--tag", "1.0.0"],
        &["--tag", "v1.0.0;rm"],
        &["--tag", "v1.0.0\nv1.0.0"],
        &["--tag", "v1.0.0", "--tag", "v1.1.0"],
        &["--tag", "v1.1.0", "--bogus"],
        &["--tag", "v1.1.0", "--watch-minutes", "x"],
        &["--tag", "v1.1.0", "--watch-minutes", "99999"],
        &["--tag", "v1.1.0", "--approved-by", "-x"],
        &["--tag", "v1.1.0", "--approved-by", "a b"],
        &["--from-ssh", "--tag", "v1.1.0"],
        &["--from-ssh", "--approved-by", "alice"],
    ] {
        let run = f.deploy(args);
        assert_eq!(run.code, Some(2), "{args:?}: {}", run.text);
    }
    for original in [
        "--tag v1.1.0; touch /tmp/x",
        "--tag v1.1.0 --config /etc/passwd",
        "--tag v1.1.0 --from-ssh",
        "--tag $(id)",
        "--tag v1.1.0\n--dry-run",
        "",
    ] {
        let mut cmd = f.deploy_command(&["--from-ssh"]);
        cmd.env("SSH_ORIGINAL_COMMAND", original);
        let run = finish(cmd.output().unwrap());
        assert_eq!(run.code, Some(2), "{original:?}: {}", run.text);
    }
    let mut cmd = command(f.root(), "sh");
    cmd.arg(format!("{SCRIPTS}/deploy.sh"))
        .args(["--config", "/nonexistent/deploy.conf", "--tag", "v1.1.0"]);
    assert_eq!(finish(cmd.output().unwrap()).code, Some(2));

    assert_eq!(snapshot(f.root()), before);
}

/// Index of the first line of `calls` that is exactly `line`.
fn call_at(calls: &str, line: &str) -> usize {
    calls
        .lines()
        .position(|l| l == line)
        .unwrap_or_else(|| panic!("no {line:?} in:\n{calls}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn with_modules_the_old_modules_stop_before_the_new_colour_starts() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Tracker).await;
    f.bootstrap();
    assert!(f.module_pid("blue").is_some(), "blue's tracker did not start");
    f.edit_config("RUNTIME_MODULES=tracker\n", "RUNTIME_MODULES=tracker,artifacts\n");

    let run = f.deploy(&["--tag", "v1.1.0", "--watch-minutes", "0"]);

    assert_eq!(run.code, Some(0), "{}", run.text);
    assert!(
        run.text
            .contains("lists modules gitquarry.toml does not enable: artifacts"),
        "{}",
        run.text
    );
    assert!(
        run.text.contains("result=ok exit=0 tag=v1.1.0 active=green"),
        "{}",
        run.text
    );
    let calls = f.calls();
    assert!(
        call_at(&calls, "stop-modules blue") < call_at(&calls, "start green v1.1.0"),
        "{calls}"
    );
    assert_eq!(f.overlap(), "", "two trackers ran at once");
    assert!(f.wait_ready(f.ports.green_web));
    assert!(f.module_pid("green").is_some(), "green runs without its tracker");
    assert!(
        f.module_pid("blue").is_none() && f.pid("blue").is_none(),
        "blue still runs"
    );
    assert!(
        read(&f.root().join("audit")).contains("stop-modules colour=blue"),
        "no stop-modules audit event"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn with_modules_a_failed_gate_gives_the_old_colour_its_modules_back() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Tracker).await;
    f.bootstrap();

    let run = f.deploy_broken();

    assert_eq!(run.code, Some(1), "{}", run.text);
    assert!(run.text.contains("503 not ready: module:tracker"), "{}", run.text);
    assert!(run.text.contains("green stopped, blue kept serving"), "{}", run.text);
    let calls = f.calls();
    let expected = [
        "stop-modules blue",
        &format!("start green {BROKEN}"),
        "stop green",
        "start-modules blue v1.0.0",
    ];
    let mut lines = calls.lines();
    for line in expected {
        assert!(
            lines.any(|l| l == line),
            "{line:?} missing or out of order in:\n{calls}"
        );
    }
    assert!(!calls.contains("flip") && !calls.contains("stop blue"), "{calls}");
    assert_eq!(f.overlap(), "", "two trackers ran at once");
    assert_eq!(f.state("active"), "blue");
    assert!(f.wait_ready(f.ports.blue_web), "blue is not ready again");
    assert!(
        f.module_pid("green").is_none() && f.pid("green").is_none(),
        "green still runs"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn with_modules_a_rollback_stops_the_new_modules_before_the_old_colour_starts() {
    if !tools_available() {
        return;
    }
    let f = Fixture::new(Instance::Tracker).await;
    f.bootstrap();

    let mut deploy = f
        .deploy_command(&["--tag", "v1.1.0", "--watch-minutes", "2"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    kill_green_after_the_flip(&f, &mut deploy);
    let run = finish(deploy.wait_with_output().unwrap());

    assert_eq!(run.code, Some(3), "{}", run.text);
    assert!(
        run.text.contains("result=rolled-back exit=3 tag=v1.1.0 active=blue"),
        "{}",
        run.text
    );
    let calls = f.calls();
    let after_flip = call_at(&calls, "flip green");
    let stop_green_modules = call_at(&calls, "stop-modules green");
    let start_blue = call_at(&calls, "start blue v1.0.0");
    assert!(
        after_flip < stop_green_modules && stop_green_modules < start_blue,
        "{calls}"
    );
    assert_eq!(f.overlap(), "", "two trackers ran at once");
    assert!(f.wait_ready(f.ports.blue_web), "blue is not back");
    assert!(f.module_pid("blue").is_some(), "blue came back without its tracker");
}
