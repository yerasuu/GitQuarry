//! `gitquarry rotate internal-token --out FILE`: writes a new shared token
//! for a core<->module pair to a new 0600 file and prints how to roll it out.
//! It never edits a config and never prints the token: the operator points
//! the tomls at the file with a `file:` source. The rollout it prints is the
//! one `docs/secret-rotation.md` explains.
//!
//! Exit status: 0 when the file was written, 1 when it couldn't be, 2 on bad
//! arguments.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::TryRng;
use rand::rngs::SysRng;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
usage: gitquarry rotate internal-token --out FILE

Writes a new random internal_token (256 bits from the OS, URL-safe base64)
to FILE, created with mode 0600; an existing FILE is never overwritten. The
token is never printed. Prints the three phases that roll it out to a core
section ([federation], [tracker] or [artifacts]) and its module's own toml
without a moment where one side refuses the other.

Exits 0 when FILE was written, 1 when it couldn't be, 2 on bad arguments.";

const TOKEN_BYTES: usize = 32;

/// Runs the command; `rest` is everything after `rotate`.
pub fn run(rest: &[String]) -> ExitCode {
    let out = match parse_args(rest) {
        Ok(Some(out)) => out,
        Ok(None) => {
            // stdout, not tracing, because --help output is the CLI's answer
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            // stderr, not tracing: no subscriber is installed for this
            // command, and this is the whole diagnostic of a usage error.
            eprintln!("rotate: {message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // A `file:` source must be absolute, and this is what the operator pastes.
    let out = std::path::absolute(&out).unwrap_or(out);
    match write_token(&out) {
        Ok(()) => {
            // stdout, not tracing, because the instructions are the answer
            println!("{}", instructions(&out));
            ExitCode::SUCCESS
        }
        Err(message) => {
            // stderr, not tracing: no subscriber is installed for this command
            eprintln!("rotate: {message}");
            ExitCode::FAILURE
        }
    }
}

/// `Ok(None)` asks for the usage text.
fn parse_args(rest: &[String]) -> Result<Option<PathBuf>, String> {
    let mut it = rest.iter();
    match it.next().map(String::as_str) {
        Some("internal-token") => {}
        Some("--help" | "-h") => return Ok(None),
        Some(other) => return Err(format!("unknown secret `{other}`")),
        None => return Err("missing what to rotate".to_owned()),
    }
    let mut out = None;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--out" if out.is_some() => return Err("--out given twice".to_owned()),
            "--out" => out = Some(PathBuf::from(it.next().ok_or("--out needs a value")?)),
            "--help" | "-h" => return Ok(None),
            other => return Err(format!("unexpected argument `{other}`")),
        }
    }
    out.map(Some).ok_or_else(|| "--out is required".to_owned())
}

fn write_token(out: &Path) -> Result<(), String> {
    let mut raw = [0u8; TOKEN_BYTES];
    SysRng
        .try_fill_bytes(&mut raw)
        .map_err(|e| format!("the OS random source failed: {e}"))?;
    let token = URL_SAFE_NO_PAD.encode(raw);
    // `create_new` so a typo can't replace a token a running process reads,
    // and the mode is set at creation so the file is never readable by others.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => {
                format!("{} already exists; refusing to overwrite it", out.display())
            }
            _ => format!("couldn't create {}: {e}", out.display()),
        })?;
    file.write_all(token.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("couldn't write {}: {e}", out.display()))
}

fn instructions(out: &Path) -> String {
    let source = format!("file:{}", out.display());
    format!(
        "\
wrote a new internal token to {path} (mode 0600)

Roll it out to one pair at a time: a section of gitquarry.toml ([federation],
[tracker] or [artifacts]) and that module's own toml. In each phase, edit both
files, then restart the two processes one at a time; start a phase only once
both run the previous one's config. The processes must be able to read
{path}.

  A. internal_token_previous = \"{source}\"
     (internal_token keeps the old value: both now accept the new token)
  B. internal_token = \"{source}\"
     internal_token_previous = <the old internal_token value or source>
     (both now send the new token and still accept the old one)
  C. remove internal_token_previous
     (the old token is refused from now on)

`gitquarry config check` warns if internal_token_previous equals
internal_token. See docs/secret-rotation.md.",
        path = out.display()
    )
}
