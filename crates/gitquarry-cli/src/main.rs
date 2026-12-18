//! `gq`: a `gh`-style client of a GitQuarry server's `/_api/v1`, for people
//! and AI agents. See `gq --help` and the README's "Command-line client".

mod cli;
mod client;
mod commands;
mod config;
mod error;
mod output;
mod paging;

use clap::Parser;
use cli::Cli;
use error::Error;
use output::Output;
use std::process::ExitCode;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if e.use_stderr() => return usage_error(&e),
        Err(e) => e.exit(),
    };
    let out = Output {
        json: cli.global.json || matches!(cli.command, cli::Command::Api(_)),
        verbose: cli.global.verbose,
    };
    match commands::run(cli, out).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            out.error(&e);
            ExitCode::from(e.exit_code())
        }
    }
}

/// Clap's own message on stderr, exit 2; under `--json` also the error
/// document on stdout, so a caller parsing stdout never meets an empty one.
fn usage_error(e: &clap::Error) -> ExitCode {
    if std::env::args_os().any(|arg| arg == "--json") {
        let rendered = e.render().to_string();
        let first = rendered.lines().next().unwrap_or_default();
        let message = first.strip_prefix("error: ").unwrap_or(first);
        output::json(&Error::usage(message).with_hint("see gq --help").to_json());
    }
    let _ = e.print();
    ExitCode::from(2)
}
