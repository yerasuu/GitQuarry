//! `gitquarry config check [--config PATH]`: validates `gitquarry.toml` the
//! way startup reads it, without starting a listener or writing anything,
//! as the deploy gate (`scripts/deploy/deploy.sh`) and for operators.
//!
//! Output, a contract with that script: one line per check on stdout,
//! `<ok|warn|fail> <check>: <detail>`, no colour. A secret's value is never
//! printed, only its source kind (`literal`, `env:NAME`, `file:PATH`).
//!
//! Exit status: 0 when nothing failed (warnings allowed), 1 when any check
//! failed, 2 on bad arguments.

use anyhow::{Context, Result};
use gitquarry_config::{ConfigFile, Secret};
use gitquarry_core::config::Config;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage;
use serde::Deserialize;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

const USAGE: &str = "\
usage: gitquarry config check [--config PATH] [--set KEY=VALUE]...

Validates the configuration without starting the server or writing to any
bucket: resolves every secret source (env:, file:) and checks file modes as
startup does, opens each bucket with its passphrase (an uninitialised bucket
is reported, not created), validates [federation], [tracker] and
[artifacts], reading the module binaries' own config files when found (what
would stop gitquarry-federation from starting is a warning), and reports the [webhooks] destination policy and the [mirrors] asset ranges.

PATH defaults to the usual lookup: $GITQUARRY_CONFIG, ./gitquarry.toml, the
git root's gitquarry.toml, then the user config dir.

One line per check on stdout, `ok`, `warn` or `fail` first. Exits 0 when
nothing failed, 1 when a check failed, 2 on bad arguments.";

/// Keys whose value is a secret source: the bucket passphrase and the
/// modules' shared tokens are [`Secret`]s, the S3/R2 credentials are
/// resolved on any table with a `driver` key (see `gitquarry_config`).
const SECRET_KEYS: [&str; 3] = ["passphrase", "internal_token", "internal_token_previous"];
const BACKEND_SECRET_KEYS: [&str; 2] = ["access_key_id", "secret_access_key"];

/// The config files the module binaries read, named as in each module
/// crate's `config.rs`. Of those crates only federation's is linked, for its
/// config rules ([`load_module`]).
const FEDERATION_FILE: ConfigFile = ConfigFile {
    env_var: "GITQUARRY_FEDERATION_CONFIG",
    local_name: "gitquarry-federation.toml",
    global_name: "gitquarry-federation.toml",
};
const TRACKER_FILE: ConfigFile = ConfigFile {
    env_var: "GITQUARRY_TRACKER_CONFIG",
    local_name: "gitquarry-tracker.toml",
    global_name: "gitquarry-tracker.toml",
};
const ARTIFACTS_FILE: ConfigFile = ConfigFile {
    env_var: "GITQUARRY_ARTIFACTS_CONFIG",
    local_name: "gitquarry-artifacts.toml",
    global_name: "gitquarry-artifacts.toml",
};

#[derive(Clone, Copy)]
enum Status {
    Ok,
    Warn,
    Fail,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Fail => "fail",
        })
    }
}

#[derive(Default)]
struct Report {
    failed: bool,
}

impl Report {
    fn line(&mut self, status: Status, check: &str, detail: impl fmt::Display) {
        if matches!(status, Status::Fail) {
            self.failed = true;
        }
        // stdout, not tracing, because these lines are the command's answer;
        // newlines are folded so each check stays one line for grep.
        println!(
            "{status} {check}: {}",
            detail.to_string().trim_end().replace('\n', "; ")
        );
    }
}

/// Runs the command; `rest` is everything after `config`.
///
/// # Panics
///
/// If a global tracing subscriber is already installed: this one installs
/// its own, so `main` must call it before setting any.
pub async fn run(rest: &[String]) -> ExitCode {
    let (sets, rest) = take_sets(rest);
    if let Err(e) = gitquarry_config::set_cli("GITQUARRY_CONFIG", None, sets) {
        // `config-check` is a CLI subcommand whose output is the answer, not a log line.
        eprintln!("config check: {e:#}");
        return ExitCode::from(2);
    }
    let explicit = match parse_args(&rest) {
        Ok(Some(path)) => path,
        Ok(None) => {
            // stdout, not tracing, because --help output is the CLI's answer
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            // stderr, not tracing: no subscriber is installed yet, and this
            // is the whole diagnostic of a usage error.
            eprintln!("config check: {message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    tracing_subscriber::fmt()
        .with_ansi(false)
        .event_format(WarnLine)
        .with_writer(std::io::stdout)
        .with_max_level(Level::WARN)
        .init();

    let mut report = Report::default();
    check(explicit, &mut report).await;
    if report.failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The `--set KEY=VALUE` pairs of `rest`, and `rest` without them.
fn take_sets(rest: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut sets, mut others) = (Vec::new(), Vec::new());
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        if arg == "--set" {
            sets.extend(it.next().cloned());
        } else {
            others.push(arg.clone());
        }
    }
    (sets, others)
}

/// `Ok(None)` asks for the usage text; `Ok(Some(None))` means no `--config`.
fn parse_args(rest: &[String]) -> Result<Option<Option<PathBuf>>, String> {
    let mut it = rest.iter();
    match it.next().map(String::as_str) {
        Some("check") => {}
        Some("--help" | "-h") => return Ok(None),
        Some(other) => return Err(format!("unknown subcommand `{other}`")),
        None => return Err("missing subcommand".to_owned()),
    }
    let mut config = None;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--config" if config.is_some() => return Err("--config given twice".to_owned()),
            "--config" => config = Some(PathBuf::from(it.next().ok_or("--config needs a value")?)),
            "--help" | "-h" => return Ok(None),
            other => return Err(format!("unexpected argument `{other}`")),
        }
    }
    Ok(Some(config))
}

async fn check(explicit: Option<PathBuf>, report: &mut Report) {
    let path = match explicit {
        Some(path) => std::path::absolute(&path).unwrap_or(path),
        None => match Config::resolve_path() {
            Ok(path) => path,
            Err(e) => return report.line(Status::Fail, "config", format_args!("{e:#}")),
        },
    };
    report.line(Status::Ok, "config", path.display());

    let Some(raw) = read_raw(&path, report) else {
        return;
    };
    let config = match Config::load_from(&path) {
        Ok(config) => config,
        Err(e) => return report.line(Status::Fail, "load", format_args!("{e:#}")),
    };
    report.line(Status::Ok, "load", "every secret source resolved");
    report_sources(&raw, "", report);

    let buckets = raw.get("buckets").and_then(toml::Value::as_table);
    for name in buckets.into_iter().flat_map(toml::Table::keys) {
        check_bucket(&config, name, report).await;
    }

    let modules = [
        (
            "federation",
            FEDERATION_FILE,
            config
                .federation()
                .map(|s| (&s.internal_token, s.internal_token_previous.as_ref())),
        ),
        (
            "tracker",
            TRACKER_FILE,
            config
                .tracker()
                .map(|s| (&s.internal_token, s.internal_token_previous.as_ref())),
        ),
        (
            "artifacts",
            ARTIFACTS_FILE,
            config
                .artifacts()
                .map(|s| (&s.internal_token, s.internal_token_previous.as_ref())),
        ),
    ];
    for (module, file, section) in modules {
        check_module(module, &file, section, report);
    }

    let state = if raw.contains_key("webhooks") {
        "valid"
    } else {
        "absent"
    };
    report.line(
        Status::Ok,
        "webhooks",
        format_args!("[webhooks] {state}: {}", config.webhooks()),
    );
    let state = if raw.contains_key("mirrors") { "valid" } else { "absent" };
    report.line(
        Status::Ok,
        "mirrors",
        format_args!("[mirrors] {state}: {}", config.mirrors().asset_trust),
    );
}

/// The file as plain TOML, read apart from the loader so the source kinds
/// can be reported. A parse error is reported by line only: the parser's
/// own message quotes the offending line, which may hold a literal secret.
fn read_raw(path: &Path, report: &mut Report) -> Option<toml::Table> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            report.line(
                Status::Fail,
                "config",
                format_args!("couldn't read {}: {e}", path.display()),
            );
            return None;
        }
    };
    match text.parse::<toml::Table>() {
        Ok(table) => Some(table),
        Err(e) => {
            let line = e.span().map(|span| text[..span.start].lines().count().max(1));
            let at = line.map(|line| format!(" at line {line}")).unwrap_or_default();
            report.line(
                Status::Fail,
                "load",
                format_args!("{} is not valid TOML{at}: {}", path.display(), e.message()),
            );
            None
        }
    }
}

/// One line per secret key in `table`, at any depth, naming its source kind.
fn report_sources(table: &toml::Table, prefix: &str, report: &mut Report) {
    let is_backend = table.contains_key("driver");
    for (key, value) in table {
        match value {
            toml::Value::String(raw)
                if SECRET_KEYS.contains(&key.as_str())
                    || (is_backend && BACKEND_SECRET_KEYS.contains(&key.as_str())) =>
            {
                report.line(Status::Ok, &format!("secret {prefix}{key}"), source_kind(raw));
            }
            toml::Value::Table(inner) => report_sources(inner, &format!("{prefix}{key}."), report),
            _ => {}
        }
    }
}

/// `literal`, or the source itself: `env:NAME` and `file:PATH` name where
/// the value lives, never the value.
fn source_kind(raw: &str) -> &str {
    if raw.starts_with("env:") || raw.starts_with("file:") {
        raw
    } else {
        "literal"
    }
}

/// Opens the bucket's encryption config as startup does, but with
/// [`bootstrap::open_cipher`], which never creates one, and over a
/// memory-cached backend: the configured disk cache belongs to a running
/// server, and building a backend over it empties it.
async fn check_bucket(config: &Config, name: &str, report: &mut Report) {
    let check = format!("bucket {name}");
    let outcome = async {
        let bucket = config.bucket(name)?;
        let backend = storage::build_backend(bucket)
            .context("couldn't open the backend")?
            .backend;
        let (_, etag) = backend
            .get(bootstrap::ENCRYPTION_META_KEY)
            .await
            .with_context(|| format!("couldn't read {}", bootstrap::ENCRYPTION_META_KEY))?;
        if etag.is_none() {
            return Ok(false);
        }
        bootstrap::open_cipher(backend.as_ref(), bucket.passphrase.expose()).await?;
        Ok::<_, anyhow::Error>(true)
    }
    .await;
    match outcome {
        Ok(true) => report.line(Status::Ok, &check, "the passphrase opens the bucket"),
        Ok(false) => report.line(
            Status::Ok,
            &check,
            format_args!(
                "not initialised (no {}; the server creates it on its first start)",
                bootstrap::ENCRYPTION_META_KEY
            ),
        ),
        Err(e) => report.line(Status::Fail, &check, format_args!("{e:#}")),
    }
}

/// The keys of a module's own config this command reads. A module's file
/// is informational: whatever is wrong with it is a warning, since that
/// binary validates it on its own start.
#[derive(Deserialize)]
struct ModuleConfig {
    internal_token: Option<Secret>,
    internal_token_previous: Option<Secret>,
}

/// The two tokens in a module's own config, read as its binary would.
///
/// `gitquarry-federation` refuses to start on far more than a file that
/// doesn't parse (an address off loopback, a key it doesn't know), so its own
/// loader is what reads the file.
fn load_module(module: &str, file: &ConfigFile, path: &Path) -> Result<ModuleConfig> {
    if module != "federation" {
        return file.load(path, "the module's own config");
    }
    let config = gitquarry_federation::config::Config::load_from(path)?;
    Ok(ModuleConfig {
        internal_token: Some(config.internal_token),
        internal_token_previous: config.internal_token_previous,
    })
}

/// `section` is the module's `internal_token` and `internal_token_previous`
/// in `gitquarry.toml`, `None` when its section is absent.
fn check_module(module: &str, file: &ConfigFile, section: Option<(&Secret, Option<&Secret>)>, report: &mut Report) {
    let state = if section.is_some() { "valid" } else { "absent" };
    report.line(Status::Ok, module, format_args!("[{module}] {state}"));
    if let Some((current, previous)) = section {
        warn_unrotated(module, &format!("[{module}]"), current, previous, report);
    }

    let check = format!("{module}-config");
    let path = match file.resolve_path() {
        Ok(path) if path.is_file() => path,
        Ok(path) => return report.line(Status::Ok, &check, format_args!("not found ({})", path.display())),
        Err(e) => return report.line(Status::Ok, &check, format_args!("not found ({e:#})")),
    };
    let own = match load_module(module, file, &path) {
        Ok(own) => own,
        Err(e) => return report.line(Status::Warn, &check, format_args!("{e:#}")),
    };
    if let Some(own_token) = &own.internal_token {
        let file = path.display().to_string();
        warn_unrotated(&check, &file, own_token, own.internal_token_previous.as_ref(), report);
    }
    match (section.map(|(current, _)| current), own.internal_token) {
        (Some(core), Some(own)) if core.expose() != own.expose() => report.line(
            Status::Warn,
            &check,
            format_args!(
                "{}: internal_token differs from [{module}].internal_token in gitquarry.toml",
                path.display()
            ),
        ),
        (Some(_), Some(_)) => report.line(
            Status::Ok,
            &check,
            format_args!("{}: internal_token matches [{module}]", path.display()),
        ),
        _ => report.line(Status::Ok, &check, format_args!("{}: loads", path.display())),
    }
}

/// A previous token equal to the current one is accepted by the loader but
/// means the rotation it belongs to never changed the token.
fn warn_unrotated(check: &str, place: &str, current: &Secret, previous: Option<&Secret>, report: &mut Report) {
    if previous.is_some_and(|previous| previous.expose() == current.expose()) {
        report.line(
            Status::Warn,
            check,
            format_args!("{place}: internal_token_previous equals internal_token, so the token was not rotated"),
        );
    }
}

/// Prints a tracing event as a check line, so the loader's warnings
/// (`gitquarry_config`'s file mode checks) read like every other line.
struct WarnLine;

impl<S, N> FormatEvent<S, N> for WarnLine
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(&self, ctx: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &Event<'_>) -> fmt::Result {
        write!(writer, "{} load: ", Status::Warn)?;
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}
