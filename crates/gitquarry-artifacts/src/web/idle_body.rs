//! A download body that gives up on a client that stops reading.

use axum::body::{Body, Bytes};
use futures::{Stream, StreamExt};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::mpsc;
use tokio_util::io::ReaderStream;

const CHUNK_BYTES: usize = 64 * 1024;

/// What the connection polls: the chunks a [`pump`] task hands over, and an
/// error instead of the end of the stream when that task gave up.
struct Chunks {
    rx: mpsc::Receiver<io::Result<Bytes>>,
    gave_up: Arc<AtomicBool>,
    done: bool,
}

impl Stream for Chunks {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.done {
            return Poll::Ready(None);
        }
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(item)) => {
                self.done = item.is_err();
                Poll::Ready(Some(item))
            }
            Poll::Ready(None) => {
                self.done = true;
                if self.gave_up.load(Ordering::Acquire) {
                    Poll::Ready(Some(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the client stopped reading the download",
                    ))))
                } else {
                    Poll::Ready(None)
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Reads `file` in a task of its own and returns a body of what it reads.
/// The task owns `slot` and the file, and is the only clock: if a chunk waits
/// `idle` for the client to take it, the task drops the file and the slot and
/// the body ends in an error, so the connection is cut rather than closed as
/// if the file had ended.
///
/// The clock can't live in the body. Hyper polls a body only while the socket
/// accepts writes, so a client that stops reading stops the polling, and a
/// timer woken from inside `poll_next` would never run. The task instead
/// blocks in `Sender::send` on a channel of one chunk, which is exactly "the
/// client hasn't taken the last chunk", and `timeout` runs on the runtime's
/// timer whether or not anyone polls the body. Dropping the body (client gone,
/// or the last byte sent) closes the channel and ends the task at once.
///
/// A client that reads at all, however slowly, never trips it: the limit
/// applies to the wait for one chunk, not to the whole transfer. The slot
/// frees once the last chunk is handed to the channel, so the final
/// `CHUNK_BYTES` and whatever the socket buffers still reach the client after
/// it; the file is closed by then.
pub(crate) fn idle_limited(file: tokio::fs::File, slot: OwnedSemaphorePermit, idle: Duration) -> Body {
    let (tx, rx) = mpsc::channel(1);
    let gave_up = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&gave_up);
    tokio::spawn(async move {
        let _slot = slot;
        let mut chunks = ReaderStream::with_capacity(file, CHUNK_BYTES);
        while let Some(item) = chunks.next().await {
            let failed = item.is_err();
            match tokio::time::timeout(idle, tx.send(item)).await {
                Ok(Ok(())) if !failed => {}
                Ok(_) => return,
                Err(_elapsed) => {
                    // Set before `tx` drops, so the body that sees the closed
                    // channel also sees why.
                    flag.store(true, Ordering::Release);
                    tracing::warn!(target: "gitquarry_artifacts::download", idle_secs = idle.as_secs(), "dropping a download whose client stopped reading");
                    return;
                }
            }
        }
    });
    Body::from_stream(Chunks {
        rx,
        gave_up,
        done: false,
    })
}
