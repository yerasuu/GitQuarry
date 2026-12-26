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
use gitquarry_config::Secret;
use gitquarry_core::config::Config;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage;
use gitquarry_wire::without_contents;
use s3db::BackendConfig;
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
[artifacts], and reports the [webhooks] destination policy and the [mirrors]
asset ranges.

The config file of each module binary is read too, when found, under the rules
that binary starts with. What would stop it from starting is a failure if
gitquarry.toml enables the module, and a warning if it doesn't or if the file
or one of its secrets is out of reach from here (another user's, or an env:
variable only the module's service sets). A module's own bucket isn't opened.

A bucket on an endpoint that may lack conditional deletes is a warning while
allow_unconditional_delete is not set.

PATH defaults to the usual lookup: $GITQUARRY_CONFIG, ./gitquarry.toml, the
git root's gitquarry.toml, then the user config dir.

One line per check on stdout, `ok`, `warn` or `fail` first. Exits 0 when
nothing failed, 1 when a check failed, 2 on bad arguments.";

/// Keys whose value is a secret source: the bucket passphrase and the
/// modules' shared tokens are [`Secret`]s, the S3/R2 credentials are
/// resolved on any table with a `driver` key (see `gitquarry_config`).
const SECRET_KEYS: [&str; 3] = ["passphrase", "internal_token", "internal_token_previous"];
const BACKEND_SECRET_KEYS: [&str; 2] = ["access_key_id", "secret_access_key"];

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

    check_module(
        "federation",
        config
            .federation()
            .map(|s| (&s.internal_token, s.internal_token_previous.as_ref())),
        gitquarry_federation::config::Config::resolve_path(),
        |path| {
            gitquarry_federation::config::Config::load_from(path)
                .map(|c| (c.internal_token, c.internal_token_previous, c.backend))
        },
        report,
    );
    check_module(
        "tracker",
        config
            .tracker()
            .map(|s| (&s.internal_token, s.internal_token_previous.as_ref())),
        gitquarry_config::tracker::Config::resolve_path(),
        |path| {
            gitquarry_config::tracker::Config::load_from(path)
                .map(|c| (c.internal_token, c.internal_token_previous, c.backend))
        },
        report,
    );
    check_module(
        "artifacts",
        config
            .artifacts()
            .map(|s| (&s.internal_token, s.internal_token_previous.as_ref())),
        gitquarry_config::artifacts::Config::resolve_path(),
        |path| {
            gitquarry_config::artifacts::Config::load_from(path)
                .map(|c| (c.internal_token, c.internal_token_previous, c.backend))
        },
        report,
    );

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
        format_args!("[mirrors] {state}: {}", config.mirrors()),
    );
}

/// The file as plain TOML, read apart from the loader so the source kinds
/// can be reported.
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
    match gitquarry_config::parse_table(&text) {
        Ok(table) => Some(table),
        Err(e) => {
            report.line(Status::Fail, "load", format_args!("{} is {e}", path.display()));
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
/// server.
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
                "not initialised (no {}; {})",
                bootstrap::ENCRYPTION_META_KEY,
                if config.web().enabled {
                    "the server creates it on its first start"
                } else {
                    "`gitquarry init` creates it, and the server won't start without it"
                }
            ),
        ),
        Err(e) => report.line(Status::Fail, &check, without_contents(&e)),
    }
    if let Ok(bucket) = config.bucket(name) {
        warn_conditional_deletes(&check, &bucket.backend, report);
    }
}

/// Whether the endpoint has conditional deletes is only known by making one,
/// which this command doesn't: AWS itself has them, any other may not.
fn warn_conditional_deletes(check: &str, backend: &BackendConfig, report: &mut Report) {
    let may_lack_them = match backend {
        BackendConfig::S3(s3) => s3.endpoint_url.is_some() && !s3.allow_unconditional_delete,
        BackendConfig::R2(r2) => !r2.allow_unconditional_delete,
        _ => false,
    };
    if may_lack_them {
        report.line(
            Status::Warn,
            check,
            "allow_unconditional_delete is not set: on an endpoint without conditional deletes (MinIO, R2) \
             revoking a token and deleting a user, a group or a package fail (docs/configuration.md)",
        );
    }
}

/// Why the config a module's binary reads can't be judged from here: that
/// binary may run as another user, or get its `env:` secrets from its own
/// service unit. `None` when nothing stands in the way.
fn out_of_reach(path: &Path) -> Option<String> {
    let denied = |e: &std::io::Error| e.kind() == std::io::ErrorKind::PermissionDenied;
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => return denied(&e).then(|| "this user may not read it".to_owned()),
    };
    let table = gitquarry_config::parse_table(&text).ok()?;
    SECRET_KEYS.iter().chain(&BACKEND_SECRET_KEYS).find_map(|key| {
        let source = table.get(*key)?.as_str()?;
        if let Some(name) = source.strip_prefix("env:") {
            return std::env::var_os(name)
                .is_none()
                .then(|| format!("`{key}` comes from `{name}`, which is not set in this environment"));
        }
        let file = source.strip_prefix("file:")?;
        std::fs::File::open(file)
            .is_err_and(|e| denied(&e))
            .then(|| format!("this user may not read {file}, the source of `{key}`"))
    })
}

/// `section` is the module's `internal_token` and `internal_token_previous`
/// in `gitquarry.toml`, `None` when its section is absent. `load` reads those
/// two and the bucket from the file at `own_path` as the module's binary does at startup, so
/// what it refuses is what stops that binary.
fn check_module(
    module: &str,
    section: Option<(&Secret, Option<&Secret>)>,
    own_path: Result<PathBuf>,
    load: impl FnOnce(&Path) -> Result<(Secret, Option<Secret>, BackendConfig)>,
    report: &mut Report,
) {
    let state = if section.is_some() { "valid" } else { "absent" };
    report.line(Status::Ok, module, format_args!("[{module}] {state}"));
    if let Some((current, previous)) = section {
        warn_unrotated(module, &format!("[{module}]"), current, previous, report);
    }

    let check = format!("{module}-config");
    let path = match own_path {
        // Not `is_file`: a file behind a directory this user may not enter
        // reads as absent there.
        Ok(path) if path.try_exists().unwrap_or(true) => path,
        Ok(path) => return report.line(Status::Ok, &check, format_args!("not found ({})", path.display())),
        Err(e) => return report.line(Status::Ok, &check, format_args!("not found ({e:#})")),
    };
    let (own_token, own_previous, backend) = match load(&path) {
        Ok(own) => own,
        Err(e) => {
            if let Some(why) = out_of_reach(&path) {
                let detail = format_args!("{} couldn't be checked from here: {why}", path.display());
                return report.line(Status::Warn, &check, detail);
            }
            // A module core doesn't call may be half set up, or long gone.
            let status = if section.is_some() { Status::Fail } else { Status::Warn };
            return report.line(status, &check, format_args!("{e:#}"));
        }
    };
    let shown = path.display();
    warn_unrotated(&check, &shown.to_string(), &own_token, own_previous.as_ref(), report);
    warn_conditional_deletes(&check, &backend, report);
    match section {
        Some((core, _)) if core.expose() != own_token.expose() => report.line(
            Status::Warn,
            &check,
            format_args!("{shown}: internal_token differs from [{module}].internal_token in gitquarry.toml"),
        ),
        Some(_) => report.line(
            Status::Ok,
            &check,
            format_args!("{shown}: internal_token matches [{module}]"),
        ),
        None => report.line(Status::Ok, &check, format_args!("{shown}: loads")),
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
