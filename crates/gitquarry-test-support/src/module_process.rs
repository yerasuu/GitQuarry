//! A module binary (`gitquarry-tracker`, `-artifacts`, `-federation`) run as a
//! real process on a local bucket, and a request held open on it, for tests of
//! its SIGTERM drain. Plain std sockets and threads, so a test needs no runtime
//! of its own for it. [`free_port`] and [`listens`] serve any spawned server.

use gitquarry_core::migrations::CURRENT_DATA_VERSION;
use s3db::{Backend, Cas, Singleton};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};
use tokio::net::TcpSocket;

/// The `internal_token` of every config [`ModuleProcess::start`] writes.
pub const TOKEN: &str = "shutdown-test-token";

const PASSPHRASE: &str = "secret";
const LOG: &str = "module.log";
const DATA_VERSION: Singleton = Singleton::new(".conf/data-version.json");

/// A loopback port no other caller of this function on the host gets while
/// this process lives, so it can be picked before its listener starts, or
/// left closed to get a refused connection. It is below the kernel's ephemeral
/// range (32768 and up), which `bind(0)` and outgoing connections take theirs
/// from. The UDP socket of the same number, held until the process ends,
/// claims it from other test processes, which count from the same port.
///
/// # Panics
///
/// When every port of the range is taken.
pub fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(20_000);
    loop {
        let port = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(port < 30_000, "out of test ports");
        let Ok(claim) = UdpSocket::bind(("127.0.0.1", port)) else {
            continue;
        };
        if nobody_listens(port) {
            std::mem::forget(claim);
            return port;
        }
    }
}

/// Binds without listening. A child another thread forks meanwhile holds a copy
/// of the socket until it execs, and a listening copy would keep the port's
/// server from binding while answering its readiness probe.
fn nobody_listens(port: u16) -> bool {
    let probe = TcpSocket::new_v4().and_then(|socket| {
        socket.set_reuseaddr(true)?;
        socket.bind(SocketAddr::from(([127, 0, 0, 1], port)))
    });
    probe.is_ok()
}

/// Whether process `pid` is the one listening on `port`. A successful connect
/// wouldn't say: a port from [`free_port`] is picked before the server binds it
/// and is free again once it stops, so another process can be the one
/// answering. Off Linux there are no socket tables to tell them apart, and
/// anything answering on loopback counts.
pub fn listens(pid: u32, port: u16) -> bool {
    if !Path::new("/proc/net/tcp").is_file() {
        return TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(300)).is_ok();
    }
    socket_table()
        .iter()
        .any(|s| s.state == LISTEN && s.local == port && holds_socket(pid, &s.inode))
}

/// The base URL of a loopback peer built at another wire version: any request
/// signed at this one's gets the 409 of `gitquarry_wire`'s token layer.
pub async fn peer_at_another_wire_version() -> String {
    let app = axum::Router::new().fallback(|headers: axum::http::HeaderMap| async move {
        if gitquarry_wire::ipc::wire_version_matches(&headers) {
            axum::http::StatusCode::CONFLICT
        } else {
            axum::http::StatusCode::NOT_FOUND
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("binding");
    let url = format!("http://{}", listener.local_addr().expect("reading the address"));
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

/// How many times [`ModuleProcess::start`] re-picks a port when the child
/// dies at startup. Between picking and the child's bind, a process that
/// ignores [`free_port`]'s claim (an OS service) can still take it.
const START_RETRIES: usize = 4;

/// The process, killed on drop if a failed assertion leaves it running.
pub struct ModuleProcess {
    child: Child,
    pub port: u16,
    log: PathBuf,
}

impl ModuleProcess {
    /// Writes a config under `dir` (a local bucket in `dir/bucket`,
    /// `core_internal_url` pointing at `core_url`, then `extra` lines
    /// verbatim), points `config_env` at it, runs `exe` and waits until that
    /// child listens on the port (off Linux, until anything answers on it).
    /// Re-picks the port and relaunches when the child
    /// dies right away — its port may have been stolen between the pick and
    /// the child's bind.
    pub fn start(exe: &str, config_env: &str, dir: &Path, core_url: &str, extra: &str) -> Self {
        Self::start_with_env(exe, config_env, dir, core_url, extra, &[])
    }

    /// [`Self::start`] with `env` added to the child's environment.
    pub fn start_with_env(
        exe: &str,
        config_env: &str,
        dir: &Path,
        core_url: &str,
        extra: &str,
        env: &[(&str, String)],
    ) -> Self {
        let mut last_log = String::new();
        for attempt in 0..START_RETRIES {
            match Self::start_once(exe, config_env, dir, core_url, extra, env) {
                Ok(module) => return module,
                Err(log) => {
                    last_log = log;
                    std::thread::sleep(Duration::from_millis(100 * (attempt as u64 + 1)));
                }
            }
        }
        panic!("the module never came up on any of {START_RETRIES} ports:\n{last_log}");
    }

    /// Runs `exe` on an S3 bucket whose endpoint takes connections and never
    /// answers, and returns once the module has connected to it: it is waiting
    /// for its bucket then and doesn't serve yet. The sockets are that
    /// endpoint's, to be kept for as long as the module should wait.
    pub fn start_on_a_silent_bucket(
        exe: &str,
        config_env: &str,
        dir: &Path,
        extra: &str,
    ) -> (Self, (TcpListener, TcpStream)) {
        let endpoint = TcpListener::bind("127.0.0.1:0").expect("binding the endpoint");
        let address = endpoint.local_addr().expect("reading the endpoint's address");
        endpoint.set_nonblocking(true).expect("polling the endpoint");
        let settings = format!(
            "driver = \"s3\"\nbucket = \"b\"\nregion = \"us-east-1\"\nendpoint_url = \"http://{address}\"\n\
             access_key_id = \"k\"\nsecret_access_key = \"s\"\npath_style = true\nallow_insecure_http = true\n\
             core_internal_url = \"http://127.0.0.1:1/_internal\"\n{extra}"
        );
        let module = Self::spawn(exe, config_env, dir, free_port(), &settings, &[], log_file(dir));
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok((connection, _)) = endpoint.accept() {
                return (module, (endpoint, connection));
            }
            assert!(
                Instant::now() < deadline,
                "the module never went to its bucket:\n{}",
                module.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Asserts that `exe` runs on a bucket whose reader floor is this release's
    /// data revision, and that with one above it exits before it changes the
    /// bucket, saying why. `extra` as in [`Self::start`].
    pub async fn assert_honours_the_reader_floor(exe: &str, config_env: &str, dir: &Path, extra: &str) {
        const CORE: &str = "http://127.0.0.1:1/_internal";
        std::fs::create_dir_all(dir.join("bucket")).expect("creating the bucket dir");
        set_reader_floor(dir, CURRENT_DATA_VERSION).await;
        drop(Self::start(exe, config_env, dir, CORE, extra));

        let wanted = CURRENT_DATA_VERSION + 1;
        let before = set_reader_floor(dir, wanted).await;
        let settings = local_settings(dir, CORE, extra);
        let mut module = Self::spawn(exe, config_env, dir, free_port(), &settings, &[], log_file(dir));
        let status = module.wait_exit(Duration::from_secs(300));
        assert!(!status.success());
        let log = module.log();
        assert!(log.contains(&format!("data revision {wanted} or later")), "{log}");
        let after = contents(crate::files_backend(&dir.join("bucket")).as_ref()).await;
        assert!(after == before, "the bucket was written to");
    }

    /// Asserts that `exe` drains and exits with status 0 on a SIGTERM after
    /// whatever read its stderr is gone, as when the log collector it was
    /// piped to dies. `extra` as in [`Self::start`].
    pub fn assert_stops_without_a_log_reader(exe: &str, config_env: &str, dir: &Path, extra: &str) {
        std::fs::create_dir_all(dir.join("bucket")).expect("creating the bucket dir");
        let settings = local_settings(dir, "http://127.0.0.1:1/_internal", extra);
        let mut module = Self::spawn(exe, config_env, dir, free_port(), &settings, &[], Stdio::piped());
        module.wait_listening().expect("starting the module");
        drop(module.child.stderr.take());

        module.sigterm();

        let status = module.wait_exit(Duration::from_secs(10));
        assert!(status.success(), "{status}");
    }

    fn start_once(
        exe: &str,
        config_env: &str,
        dir: &Path,
        core_url: &str,
        extra: &str,
        env: &[(&str, String)],
    ) -> Result<Self, String> {
        let port = free_port();
        std::fs::create_dir_all(dir.join("bucket")).expect("creating the bucket dir");
        let settings = local_settings(dir, core_url, extra);
        let mut module = Self::spawn(exe, config_env, dir, port, &settings, env, log_file(dir));
        module.wait_listening()?;
        Ok(module)
    }

    /// `Err` with the log when the process exits instead.
    fn wait_listening(&mut self) -> Result<(), String> {
        // The module derives its key first: seconds of CPU in a debug build,
        // minutes on a machine running many of them at once.
        let deadline = Instant::now() + Duration::from_secs(300);
        while !self.is_listening() {
            if let Some(status) = self.child.try_wait().expect("polling the module") {
                // Died at startup — most likely the port was claimed
                // between the pick and the child's bind.
                return Err(format!("the module exited ({status}) at startup:\n{}", self.log()));
            }
            assert!(Instant::now() < deadline, "the module never listened:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    /// Runs `exe` on a config of `settings` plus what every module needs.
    fn spawn(
        exe: &str,
        config_env: &str,
        dir: &Path,
        port: u16,
        settings: &str,
        env: &[(&str, String)],
        stderr: Stdio,
    ) -> Self {
        let config = dir.join("module.toml");
        crate::private_file::write_private(
            &config,
            format!(
                "passphrase = \"{PASSPHRASE}\"\nlisten = \"127.0.0.1:{port}\"\ninternal_token = \"{TOKEN}\"\n{settings}\n"
            ),
        )
        .expect("writing the config");
        let mut command = Command::new(exe);
        command
            .env(config_env, &config)
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "info")
            .envs(env.iter().map(|(name, value)| (name, value)))
            .stdout(Stdio::null())
            .stderr(stderr);
        // Linux refuses to exec a file open for writing, and a child another
        // test forks holds the descriptor of an `exe` just written until it
        // execs.
        let deadline = Instant::now() + Duration::from_secs(10);
        let child = loop {
            match command.spawn() {
                Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                spawned => break spawned.expect("spawning the module"),
            }
        };
        ModuleProcess {
            child,
            port,
            log: dir.join(LOG),
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn sigterm(&self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("running kill");
        assert!(status.success());
    }

    fn is_listening(&self) -> bool {
        listens(self.child.id(), self.port)
    }

    /// Waits until the child stops listening, the first visible effect of a drain.
    pub fn wait_refusing(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.is_listening() {
            assert!(
                Instant::now() < deadline,
                "still accepting after SIGTERM:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().expect("polling the module").is_none()
    }

    pub fn wait_exit(&mut self, within: Duration) -> ExitStatus {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().expect("polling the module") {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "still running after {within:?}:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Waits until the log holds `text`.
    pub async fn wait_log(&self, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.log().contains(text) {
            assert!(Instant::now() < deadline, "no {text:?} in the log:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// No process other than a zombie of this one is left with `needle`
    /// (the test's temp dir, on every command line the module started) in its command line.
    pub fn assert_no_process_left(needle: &Path) {
        if !Path::new("/proc").is_dir() {
            return;
        }
        let needle = needle.to_string_lossy().into_owned();
        let deadline = Instant::now() + Duration::from_secs(5);
        'retry: loop {
            for entry in std::fs::read_dir("/proc").expect("listing /proc").flatten() {
                let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                    continue;
                };
                if String::from_utf8_lossy(&cmdline).replace('\0', " ").contains(&needle) {
                    assert!(Instant::now() < deadline, "left running: {}", entry.path().display());
                    std::thread::sleep(Duration::from_millis(50));
                    continue 'retry;
                }
            }
            break;
        }
    }
}

impl Drop for ModuleProcess {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// What [`ModuleProcess::log`] reads, emptied.
fn log_file(dir: &Path) -> Stdio {
    std::fs::File::create(dir.join(LOG)).expect("creating the log").into()
}

/// The bucket is `dir/bucket`.
fn local_settings(dir: &Path, core_url: &str, extra: &str) -> String {
    format!(
        "driver = \"local\"\nbucket = {:?}\ncore_internal_url = \"{core_url}\"\n{extra}",
        dir.join("bucket").to_string_lossy()
    )
}

/// Leaves the bucket of [`local_settings`] as written by a release that only
/// `min_reader` and later can read, and returns [`contents`].
async fn set_reader_floor(dir: &Path, min_reader: u32) -> Vec<(String, Vec<u8>)> {
    let backend = crate::files_backend(&dir.join("bucket"));
    let cipher = s3db::bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
        .await
        .expect("opening the bucket");
    let (mut stored, etag) = DATA_VERSION
        .get::<serde_json::Value>(backend.as_ref(), &cipher)
        .await
        .expect("reading the data version");
    stored["min_reader"] = min_reader.into();
    let put = DATA_VERSION
        .put(backend.as_ref(), &cipher, &stored, etag.as_deref())
        .await;
    assert_eq!(put.expect("writing the data version"), Cas::Ok);
    contents(backend.as_ref()).await
}

/// Every object as stored.
async fn contents(backend: &dyn Backend) -> Vec<(String, Vec<u8>)> {
    let mut objects = Vec::new();
    for (key, _size) in backend.list_prefix("").await.expect("listing the bucket") {
        let (body, _etag) = backend.get(&key).await.expect("reading the bucket");
        objects.push((key, body));
    }
    objects.sort();
    objects
}

/// An HTTP request whose body is still being sent: the server has the
/// headers and part of the body, so the request is in flight until
/// [`Self::finish`] sends the rest.
pub struct HeldRequest {
    stream: TcpStream,
    rest: Vec<u8>,
}

impl HeldRequest {
    /// Sends `method path` with the internal token and wire version, plus
    /// `headers` (each ending in `\r\n`), a `Content-Length` for all of
    /// `body`, and only its first `sent` bytes.
    pub fn open(port: u16, method: &str, path: &str, headers: &str, body: &[u8], sent: usize) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connecting");
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nx-internal-token: {TOKEN}\r\n{}: {}\r\n{headers}\
             Content-Length: {}\r\n\r\n",
            gitquarry_wire::WIRE_VERSION_HEADER,
            gitquarry_wire::WIRE_PROTOCOL_VERSION,
            body.len()
        );
        stream.write_all(head.as_bytes()).expect("sending the head");
        stream.write_all(&body[..sent]).expect("sending the body start");
        HeldRequest {
            stream,
            rest: body[sent..].to_vec(),
        }
    }

    /// Waits until the module process `pid` has accepted this connection and
    /// read everything sent so far, the point from which a SIGTERM finds the
    /// request in flight instead of a connection still in the accept queue.
    /// Reads the kernel's socket tables, so it returns at once off Linux.
    pub fn wait_served(&self, pid: u32) {
        if !Path::new("/proc/net/tcp").is_file() {
            return;
        }
        let client = self.stream.local_addr().expect("reading the client address").port();
        let server = self.stream.peer_addr().expect("reading the server address").port();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !Self::is_served(pid, client, server) {
            assert!(Instant::now() < deadline, "the module never read the request");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The client's bytes are all acknowledged (so they reached the server's
    /// socket), and the server's socket for this connection belongs to `pid`
    /// and has an empty receive queue (so its process read them).
    fn is_served(pid: u32, client: u16, server: u16) -> bool {
        let (mut sent_acked, mut inode) = (false, None);
        for socket in socket_table() {
            if (socket.local, socket.remote) == (client, server) {
                sent_acked = socket.tx_empty;
            } else if (socket.local, socket.remote) == (server, client) && socket.rx_empty {
                inode = Some(socket.inode);
            }
        }
        sent_acked && inode.is_some_and(|inode| holds_socket(pid, &inode))
    }

    /// Sends the rest of the body and reads the response to the end; empty
    /// when the server closed the connection without answering.
    pub fn finish(mut self) -> String {
        let _ = self.stream.write_all(&self.rest);
        self.read_response()
    }

    /// Reads the response without sending the rest, waiting at most `within`;
    /// empty when the connection is closed first.
    pub fn response_without_finishing(mut self, within: Duration) -> String {
        let _ = self.stream.set_read_timeout(Some(within));
        self.read_response()
    }

    fn read_response(&mut self) -> String {
        let mut out = Vec::new();
        let _ = self.stream.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }
}

/// The state column of a listening socket in `/proc/net/tcp`.
const LISTEN: &str = "0A";

/// One row of `/proc/net/tcp`, addresses reduced to their ports.
struct Socket {
    local: u16,
    remote: u16,
    state: String,
    tx_empty: bool,
    rx_empty: bool,
    inode: String,
}

fn socket_table() -> Vec<Socket> {
    let port = |addr: &str| addr.rsplit(':').next().and_then(|p| u16::from_str_radix(p, 16).ok());
    let empty = |queue: &str| queue.trim_start_matches('0').is_empty();
    std::fs::read_to_string("/proc/net/tcp")
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter_map(|line| {
            let row = line.split_whitespace().collect::<Vec<_>>();
            let &[_, local, remote, state, queues, _, _, _, _, inode, ..] = row.as_slice() else {
                return None;
            };
            let (tx, rx) = queues.split_once(':')?;
            Some(Socket {
                local: port(local)?,
                remote: port(remote)?,
                state: state.to_owned(),
                tx_empty: empty(tx),
                rx_empty: empty(rx),
                inode: inode.to_owned(),
            })
        })
        .collect()
}

fn holds_socket(pid: u32, inode: &str) -> bool {
    let wanted = format!("socket:[{inode}]");
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|t| t.to_string_lossy() == wanted))
}
