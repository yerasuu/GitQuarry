//! The process's stdin and stdout as `rmcp` gets them. `rmcp` drops a line it
//! can't parse without a word, by design
//! (<https://github.com/modelcontextprotocol/rust-sdk/issues/938>), which
//! leaves a client whose request was mangled waiting for ever, so such lines
//! are taken out and answered here, as
//! [JSON-RPC 2.0](https://www.jsonrpc.org/specification#error_object) asks.

use rmcp::RoleServer;
use rmcp::service::RxJsonRpcMessage;
use rmcp::transport::async_rw::DEFAULT_MAX_LINE_LENGTH;
use serde_json::error::Category;
use std::io;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Written as text because `rmcp` leaves out an `id` it doesn't know, and
/// JSON-RPC 2.0 wants it null.
const PARSE_ERROR: &[u8] =
    b"{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32700,\"message\":\"Parse error\"}}\n";

/// Bytes on their way between a standard stream and `rmcp`.
const PIPE_BYTES: usize = 64 * 1024;

/// What `rmcp` reads and writes instead of stdin and stdout.
pub struct Stdio {
    pub reader: DuplexStream,
    pub writer: DuplexStream,
    /// Ends once `writer` is dropped and all it was given is on stdout, so it
    /// has to be awaited before the process exits.
    pub flushed: JoinHandle<io::Result<()>>,
}

/// Starts carrying lines between the standard streams and the ones returned.
pub fn open() -> Stdio {
    let (reader, requests) = tokio::io::duplex(PIPE_BYTES);
    let (writer, responses) = tokio::io::duplex(PIPE_BYTES);
    // One at a time: a client that sends garbage and never reads the answers
    // stops being read instead of filling memory.
    let (malformed, refusals) = mpsc::channel(1);
    tokio::spawn(forward_requests(tokio::io::stdin(), requests, malformed));
    Stdio {
        reader,
        writer,
        flushed: tokio::spawn(forward_responses(responses, refusals, tokio::io::stdout())),
    }
}

/// Copies `stdin` to `requests` but for the lines that aren't JSON, which are
/// told to `malformed`. A line past `rmcp`'s own limit is copied as it comes,
/// unchecked: `rmcp` discards it without holding it, and answers it if it finds
/// its id. So is an unfinished last line, which `rmcp` ignores.
async fn forward_requests(
    stdin: impl AsyncRead + Unpin,
    mut requests: impl AsyncWrite + Unpin,
    malformed: mpsc::Sender<()>,
) -> io::Result<()> {
    let mut stdin = BufReader::new(stdin);
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let chunk = stdin.fill_buf().await?;
        if chunk.is_empty() {
            return requests.write_all(&line).await;
        }
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let taken = newline.map_or(chunk.len(), |at| at + 1);
        if !oversized && line.len() + taken > DEFAULT_MAX_LINE_LENGTH {
            oversized = true;
            requests.write_all(&line).await?;
            line = Vec::new();
        }
        if oversized {
            requests.write_all(&chunk[..taken]).await?;
        } else {
            line.extend_from_slice(&chunk[..taken]);
        }
        stdin.consume(taken);
        if newline.is_none() {
            continue;
        }
        if !oversized {
            if is_malformed(&line) {
                // Fails only once stdout is gone, and the answer with it.
                let _ = malformed.send(()).await;
            } else {
                requests.write_all(&line).await?;
            }
            line.clear();
            line.shrink_to(PIPE_BYTES);
        }
        oversized = false;
    }
}

/// Whether `rmcp` would drop `line` as not being JSON. Read as the type `rmcp`
/// reads, so that no line it takes is refused here; one that is JSON but no
/// message is left for it to answer. A blank line is no message at all.
fn is_malformed(line: &[u8]) -> bool {
    let line = line.trim_ascii_end();
    let line = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line);
    !line.trim_ascii_start().is_empty()
        && serde_json::from_slice::<RxJsonRpcMessage<RoleServer>>(line)
            .is_err_and(|e| matches!(e.classify(), Category::Syntax | Category::Eof))
}

/// Copies `responses` to `stdout`, with a [`PARSE_ERROR`] between two of its
/// lines for each of `refusals`.
async fn forward_responses(
    responses: impl AsyncRead + Unpin,
    mut refusals: mpsc::Receiver<()>,
    mut stdout: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    let mut responses = BufReader::new(responses);
    let mut between_lines = true;
    loop {
        tokio::select! {
            Some(()) = refusals.recv(), if between_lines => stdout.write_all(PARSE_ERROR).await?,
            chunk = responses.fill_buf() => {
                let chunk = chunk?;
                let Some(last) = chunk.last() else { break };
                between_lines = *last == b'\n';
                stdout.write_all(chunk).await?;
                let written = chunk.len();
                responses.consume(written);
            }
        }
        stdout.flush().await?;
    }
    // A refused last line can still be waiting when `rmcp` sees stdin end.
    if between_lines && refusals.try_recv().is_ok() {
        stdout.write_all(PARSE_ERROR).await?;
    }
    stdout.flush().await
}
