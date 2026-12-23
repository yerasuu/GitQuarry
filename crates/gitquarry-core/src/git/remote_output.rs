//! Reads what git prints when the other end of a run is not this server's:
//! whoever answers decides how much that is, so none of it is kept without a
//! limit.

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt};

/// A million refs with names of ordinary length.
pub(super) const MAX_STDOUT: usize = 64 * 1024 * 1024;

/// How much stderr is read before the run counts as a flood. A first fetch
/// from a forge prints a line for every ref, so an honest one can get to tens of MiB.
const MAX_STDERR: u64 = 256 * 1024 * 1024;

/// How much of that is kept. git says why it failed last.
const STDERR_TAIL: usize = 64 * 1024;

/// How much of each line [`read_stderr`] shows its caller.
const LINE_START: usize = 32;

/// The other end of a git run sent more than any repository needs, and the
/// run was given up on.
#[derive(Debug)]
pub struct RemoteFlood(String);

impl RemoteFlood {
    pub(super) fn too_many_refs(max: u64) -> Self {
        Self(format!("the remote has more than {max} refs"))
    }

    /// `stderr` is that of a failed run whose memory was limited to
    /// `max_memory_bytes`: `Some` if that is what ended it. git keeps every
    /// ref it is told about, and any message without a line end, in memory
    /// before it prints them, so a flood of those never gets to its output.
    pub fn from_failed_run(stderr: &str, max_memory_bytes: u64) -> Option<Self> {
        stderr.contains("fatal: Out of memory").then(|| {
            Self(format!(
                "the remote sent more than git can hold in {max_memory_bytes} bytes of memory"
            ))
        })
    }
}

impl std::fmt::Display for RemoteFlood {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RemoteFlood {}

/// All of a git run's stdout.
///
/// # Errors
///
/// [`RemoteFlood`] over 64 MiB, with git still running: the caller kills it.
pub async fn read_stdout(stdout: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    read_stdout_up_to(stdout, MAX_STDOUT).await
}

/// [`read_stdout`] with another limit than its 64 MiB.
pub(super) async fn read_stdout_up_to(stdout: impl AsyncRead + Unpin, max: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    stdout
        .take(max as u64 + 1)
        .read_to_end(&mut out)
        .await
        .context("reading git's output")?;
    if out.len() > max {
        return Err(RemoteFlood(format!("git listed more than {max} bytes of the remote's refs")).into());
    }
    Ok(out)
}

/// Reads a git run's stderr to its end and returns the last 64 KiB, from the
/// start of a line: whatever a caller redacts from it is never cut in two.
/// `on_line` gets the first bytes (up to 32) of every line, the ones not
/// returned included, once the line ends in `\n` or `\r`.
///
/// # Errors
///
/// [`RemoteFlood`] over 256 MiB, with git still running: the caller kills it.
pub async fn read_stderr(mut stderr: impl AsyncRead + Unpin, mut on_line: impl FnMut(&[u8])) -> Result<Vec<u8>> {
    let mut chunk = vec![0; 16 * 1024];
    let mut tail = Vec::new();
    let mut line = Vec::with_capacity(LINE_START);
    let mut total = 0;
    loop {
        let read = stderr.read(&mut chunk).await.context("reading git's messages")?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_STDERR {
            return Err(RemoteFlood(format!("git printed more than {MAX_STDERR} bytes of messages")).into());
        }
        for &byte in &chunk[..read] {
            if is_line_end(byte) {
                on_line(&line);
                line.clear();
            } else if line.len() < LINE_START {
                line.push(byte);
            }
        }
        tail.extend_from_slice(&chunk[..read]);
        // Twice, so that a long stderr isn't moved down on every read.
        if tail.len() > 2 * STDERR_TAIL {
            tail.drain(..tail.len() - STDERR_TAIL);
        }
    }
    if total > STDERR_TAIL as u64 {
        let cut = tail.len().saturating_sub(STDERR_TAIL);
        let start = tail[cut..]
            .iter()
            .position(|&byte| is_line_end(byte))
            .map_or(tail.len(), |end| cut + end + 1);
        tail.drain(..start);
    }
    Ok(tail)
}

fn is_line_end(byte: u8) -> bool {
    matches!(byte, b'\r' | b'\n')
}
