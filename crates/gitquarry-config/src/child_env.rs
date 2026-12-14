//! The environment a child process starts with.
//!
//! Config secrets can come from this process's environment (`env:` sources,
//! see [`crate::Secret`]), and a child inherits all of it by default: git, and
//! whatever git runs on its own (hooks, credential helpers, `core.sshCommand`,
//! textconv drivers, a pager), could read every one of them. So a child starts
//! from an empty environment plus a few variables with no secret in them, and
//! anything else it needs is added by name by the code that spawns it.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::process::Command;
use std::sync::{PoisonError, RwLock};

/// What [`child_command`] takes from this process's environment.
///
/// `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES` and
/// `GIT_QUARANTINE_PATH` are only set inside a git hook, where they point at
/// the objects of the push being received: the `pre-receive` hook's own git
/// commands must see those objects, or every push fails
/// ([git-receive-pack: quarantine environment](https://git-scm.com/docs/git-receive-pack#_quarantine_environment)).
const INHERITED: [&str; 9] = [
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_QUARANTINE_PATH",
];

/// The proxy and TLS-trust settings HTTP clients read from the environment:
/// libcurl, which git's HTTP transport uses, and the S3 client. Without them
/// an instance behind a proxy or with a private CA can't reach the network.
/// The lowercase proxy forms are listed because curl takes them over the
/// uppercase ones, and `http_proxy` exists only in lowercase
/// ([curl: environment](https://curl.se/docs/manpage.html), proxy section);
/// `SSL_CERT_FILE`/`SSL_CERT_DIR` are the CA bundle locations curl and
/// `rustls-native-certs` accept. A proxy URL can carry credentials: they are
/// the operator's own and go only to children that talk to the network.
pub const NETWORK_ENV: [&str; 8] = [
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "https_proxy",
    "http_proxy",
    "no_proxy",
];

/// Names of the variables an `env:` source of a config this process loaded
/// read, filled by [`note_env_source`].
static ENV_SOURCES: RwLock<BTreeSet<String>> = RwLock::new(BTreeSet::new());

/// `program` with none of this process's environment but `PATH`, `HOME`,
/// the locale, `TZ`, `TMPDIR` and git's hook quarantine variables. Every
/// child process gitquarry starts is built from this; variables set on the
/// result afterwards are added on top.
pub fn child_command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    inherit(&mut cmd, &INHERITED);
    cmd
}

/// Copies each of `names` that is set in this process's environment onto
/// `cmd`; an unset one stays unset. For a variable a particular child is
/// known to read, never as a way to pass the environment along.
pub fn inherit(cmd: &mut Command, names: &[&str]) {
    for name in names {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
}

/// Copies onto `cmd` every variable an `env:` source of a config loaded by
/// this process named, so a child that loads the same config resolves the
/// same secrets and the same `--set`/`<PREFIX>__KEY` overrides. Only for a child that does load it (the `pre-receive`
/// hook); it hands that child every such secret.
pub fn inherit_env_sources(cmd: &mut Command) {
    // A panic while the set was held can't have left it inconsistent: the
    // only write is one `insert`.
    let names = ENV_SOURCES.read().unwrap_or_else(PoisonError::into_inner);
    for name in names.iter() {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    for (name, value) in crate::overrides::applied() {
        cmd.env(name, value);
    }
}

pub(crate) fn note_env_source(name: &str) {
    let mut names = ENV_SOURCES.write().unwrap_or_else(PoisonError::into_inner);
    if !names.contains(name) {
        names.insert(name.to_owned());
    }
}
