//! `gitquarry release-compat <tag-changelog/vX.Y.Z.md>`: prints the
//! compatibility the release declares (`rolling` or `stop-the-world`) for
//! a deploy script, which reads stdout and the exit status instead of
//! parsing Markdown. The format lives in
//! [`gitquarry_core::migrations::compat`].
//!
//! Exit status, a contract with the deploy script (#309):
//! - 0: the declaration is valid; stdout is exactly its value and a newline.
//! - 1: the file was read and its declaration is missing, repeated,
//!   misplaced or has an unknown value; stdout is empty.
//! - 2: bad arguments, or the file can't be read as UTF-8 text.
//!
//! Needs neither a config nor the bucket.

use gitquarry_core::migrations::compat;
use std::process::ExitCode;

const USAGE: &str = "\
usage: gitquarry release-compat <tag-changelog/vX.Y.Z.md>

Prints `rolling` or `stop-the-world`, as the release notes declare it in
their `compat:` line. Exits 0 when the declaration is valid, 1 when it is
missing or invalid, 2 on bad arguments or an unreadable file.";

pub fn run(rest: &[String]) -> ExitCode {
    let path = match rest {
        [flag] if flag == "--help" || flag == "-h" => {
            // stdout, not tracing, because --help output is the CLI's answer
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        [path] => path,
        _ => return fail(2, "expected exactly one path (see --help)"),
    };
    let notes = match std::fs::read_to_string(path) {
        Ok(notes) => notes,
        Err(e) => return fail(2, &format!("couldn't read {path}: {e}")),
    };
    match compat::declared(&notes) {
        Ok(declared) => {
            // stdout, not tracing, because this value is what the deploy script reads
            println!("{declared}");
            ExitCode::SUCCESS
        }
        Err(e) => fail(1, &format!("{path}: {e}")),
    }
}

fn fail(code: u8, message: &str) -> ExitCode {
    // stderr, not tracing: no subscriber is installed for this command, and
    // this one line is its whole diagnostic.
    eprintln!("release-compat: {message}");
    ExitCode::from(code)
}
