//! How a command takes a password or any other secret: never as an argument, which every user of
//! the machine can read in the process list and the shell keeps in its history.

use anyhow::{Context, Result, bail, ensure};
use rustix::termios::{LocalModes, OptionalActions, Termios, tcgetattr, tcsetattr};
use std::io::{BufRead, IsTerminal, Read, Stdin, Write};
use std::path::PathBuf;

/// The password in `file`, else typed twice on the terminal, else all of
/// stdin when that isn't one. One final line break is not part of it.
///
/// # Errors
///
/// An empty password, two typed ones that differ, or a file or stdin that
/// can't be read as UTF-8.
pub async fn read_password(file: Option<PathBuf>) -> Result<String> {
    read(file, "password", true).await
}

/// [`read_password`] for a secret made elsewhere (a forge's token, a one-time
/// code), so typed once. `name` says which in the prompt and the errors.
///
/// # Errors
///
/// An empty secret, or a file or stdin that can't be read as UTF-8.
pub async fn read_secret(file: Option<PathBuf>, name: &'static str) -> Result<String> {
    read(file, name, false).await
}

async fn read(file: Option<PathBuf>, name: &'static str, twice: bool) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let secret = match file {
            Some(path) => without_line_break(
                std::fs::read_to_string(&path).with_context(|| format!("couldn't read {}", path.display()))?,
            ),
            None => from_stdin(name, twice)?,
        };
        ensure!(!secret.is_empty(), "the {name} can't be empty");
        Ok(secret)
    })
    .await
    .with_context(|| format!("reading the {name}"))?
}

fn from_stdin(name: &str, twice: bool) -> Result<String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let mut text = String::new();
        stdin
            .lock()
            .read_to_string(&mut text)
            .with_context(|| format!("couldn't read the {name} from stdin"))?;
        return Ok(without_line_break(text));
    }
    let silent = Silent::new(&stdin)?;
    let secret = typed(&stdin, &format!("Enter the {name}: "))?;
    if twice && typed(&stdin, "Repeat it: ")? != secret {
        bail!("the two {name}s differ");
    }
    drop(silent);
    Ok(secret)
}

fn typed(stdin: &Stdin, prompt: &str) -> Result<String> {
    // stderr, not stdout or tracing: a prompt is neither the answer nor a log line.
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    let mut line = String::new();
    stdin
        .lock()
        .read_line(&mut line)
        .context("couldn't read the terminal")?;
    // The Enter just typed wasn't echoed either.
    eprintln!();
    Ok(without_line_break(line))
}

fn without_line_break(mut text: String) -> String {
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    text
}

/// A terminal that doesn't echo what is typed, until dropped.
struct Silent<'a> {
    terminal: &'a Stdin,
    before: Termios,
}

impl<'a> Silent<'a> {
    fn new(terminal: &'a Stdin) -> Result<Self> {
        let before = tcgetattr(terminal).context("couldn't read the terminal's settings")?;
        let mut silent = before.clone();
        silent.local_modes.remove(LocalModes::ECHO);
        tcsetattr(terminal, OptionalActions::Flush, &silent).context("couldn't turn the terminal's echo off")?;
        Ok(Silent { terminal, before })
    }
}

impl Drop for Silent<'_> {
    fn drop(&mut self) {
        let _ = tcsetattr(self.terminal, OptionalActions::Flush, &self.before);
    }
}
