//! The ref advertisement and the `upload-pack`/`receive-pack` exchanges with `git`.

use super::ClientError;
use super::auth::{Caller, still_authorized};
use super::credential::Credential;
use crate::app::{AppContext, Mirror, ResolvedRepo};
use crate::auth::entities::Permission;
use crate::mirror::{self, Commands, PushCommands};
use crate::storage::uid::Uid;
use anyhow::{Context, Result, bail};
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tracing::{debug, warn};

/// `receive-pack` request bodies are real pack data, so this stays generous
/// enough to never trip on a legitimate push (well past any real monorepo
/// pack) -- it exists only so a runaway or hostile client can't fill the
/// disk [`spool_body`] writes it to before `git` ever sees a byte of it.
pub(super) const MAX_PACK_BODY_BYTES: usize = 16 * 1024 * 1024 * 1024;

/// An `upload-pack` request is only want/have/done pkt-lines: even a v0
/// stateless negotiation that resends every have of a large history stays
/// in the tens of MiB. Past this the body is refused, decoded or not, so a
/// gzip bomb (deflate reaches ~1000:1) can't keep `git upload-pack` parsing
/// for as long as the anonymous sender likes.
pub(super) const MAX_UPLOAD_PACK_BODY_BYTES: usize = 256 * 1024 * 1024;

/// Compressed bytes fed to the gzip decoder per step. `GzDecoder` writes
/// out everything one `write_all` decodes, so this times deflate's ~1000:1
/// ceiling bounds the transient buffer: ~1 MiB, where a whole body chunk
/// (hyper hands over up to ~400 KiB) would be hundreds of MiB.
const GZIP_INPUT_STEP: usize = 1024;

/// Lands a push whose `pack` has arrived whole, then starts what follows from
/// it. Meant to run to its end even if the client leaves, as over ssh: the
/// `pre-receive` hook outlives `receive-pack`, so a push cut there could still
/// land, with no push event and nothing updated.
///
/// Whether `caller` still may push is asked here, with the mirror held: the
/// pack, and before it another push of the same repo, may have taken hours.
/// The hook asks once more before it writes the refs, as git goes over the
/// pack and the hook uploads it in between.
pub(super) async fn receive_push(
    ctx: &Arc<AppContext>,
    name: &str,
    resolved: &ResolvedRepo,
    pack: tokio::fs::File,
    caller: Caller,
) -> Result<Response> {
    let mirror = ctx.open_mirror(resolved).await?;
    if let Err(denial) = still_authorized(ctx, &caller, &resolved.uid, Permission::Developer).await? {
        return Ok(denial.into_git_response());
    }
    let (actor, credential) = caller.into_parts();
    // Snapshot before the push so the post-push block can diff against it —
    // see `events::diff_refs`'s own doc comment for why this process has no
    // other way to learn which refs a push touched.
    let before_refs = crate::events::mirror_refs(&mirror.path).await;
    let resp = receive_pack_response(ctx, name, &resolved.uid, &mirror, pack, (&actor, &credential)).await?;
    // Taken before the re-sync below, which also brings in what others pushed
    // and would blur the diff.
    let after_refs = crate::events::mirror_refs(&mirror.path).await;
    // The pre-receive hook already pushed to the bucket; this just refreshes
    // the local mirror for the next reader, same as `ssh.rs` does after a push.
    if let Err(e) = mirror::resync_after_push(&mirror.remote, &mirror.path).await {
        warn!(error = %e, "http: couldn't re-sync after push");
    }
    // Detached, same reasoning as `ssh.rs`'s own call to this:
    // `domain::repo::update_primary_language` takes its own fresh lock rather
    // than reusing `mirror`'s, which is about to be dropped at the end of this
    // function. `update_search_index` shares the same reasoning and the same
    // detached task.
    let language_ctx = Arc::clone(ctx);
    let language_uid = resolved.uid.clone();
    let language_path = mirror.path.clone();
    // Tracked, so a push that landed during a drain still gets its language
    // and index updated before exit.
    ctx.shutdown.spawn(async move {
        crate::domain::repo::update_primary_language(&language_ctx, &language_uid, &language_path).await;
        crate::domain::repo::update_search_index(&language_ctx, &language_uid, &language_path).await;
    });
    // Detached, same reasoning as the language/search-index updates above:
    // webhook/CI delivery must never make the pusher wait.
    if let (Some(before_refs), Some(after_refs)) = (before_refs, after_refs) {
        let refs = crate::events::diff_refs(&before_refs, &after_refs);
        if !refs.is_empty() {
            let event_ctx = Arc::clone(ctx);
            let event = crate::events::RepoEvent::Push {
                repo_uid: resolved.uid.clone(),
                refs,
                pusher: Some(actor),
            };
            ctx.shutdown
                .spawn(async move { crate::events::emit(&event_ctx, event) });
        }
    }
    Ok(resp)
}

/// One pkt-line: a 4-hex-digit length prefix (length of the whole line,
/// header included) followed by the payload — the framing git's smart-HTTP
/// advertisement needs around its `# service=...` preamble line.
fn pkt_line(data: &[u8]) -> Vec<u8> {
    let len = data.len() + 4;
    let mut out = format!("{len:04x}").into_bytes();
    out.extend_from_slice(data);
    out
}

const FLUSH_PKT: &[u8] = b"0000";

pub(super) async fn info_refs_response(
    ctx: &AppContext,
    name: &str,
    repo_uid: &Uid,
    mirror: &Mirror,
    git_subcmd: &str,
    actor: Option<&str>,
) -> Result<Response> {
    let service = format!("git-{git_subcmd}");
    let child = mirror::spawn_git_subcommand_http(
        ctx,
        git_subcmd,
        mirror::RepoRef { name, uid: repo_uid },
        mirror,
        true,
        actor,
        None,
    )?;
    let stdout = run_stateless_rpc(child, None).await?;

    let mut body = pkt_line(format!("# service={service}\n").as_bytes());
    body.extend_from_slice(FLUSH_PKT);
    body.extend_from_slice(&stdout);

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, format!("application/x-{service}-advertisement")),
            (header::CACHE_CONTROL, "no-cache".to_string()),
        ],
        body,
    )
        .into_response())
}

/// Streams the request into `git upload-pack` and the pack back out as git
/// produces it, so neither a long negotiation nor a large clone is ever
/// held whole in memory. The status line goes out before git has finished,
/// so a git failure past that point can only cut the stream short (the
/// client reports a protocol error) and is logged here.
///
/// Takes `mirror` by value because git reads it for as long as it runs:
/// the shared lock moves into the pump task and is released when git
/// exits, not when this function returns.
pub(super) fn upload_pack_response(
    ctx: &AppContext,
    name: &str,
    repo_uid: &Uid,
    mirror: Mirror,
    body: PackBody,
    actor: Option<&str>,
) -> Result<Response> {
    let mut child = mirror::spawn_git_subcommand_http(
        ctx,
        "upload-pack",
        mirror::RepoRef { name, uid: repo_uid },
        &mirror,
        false,
        actor,
        None,
    )?;
    let stdin = child.stdin.take().context("git stdin")?;
    let stdout = child.stdout.take().context("git stdout")?;
    let mut stderr = child.stderr.take().context("git stderr")?;
    ctx.shutdown.spawn(async move {
        let mut err_buf = Vec::new();
        let (fed, _) = tokio::join!(feed_stdin(body, stdin), stderr.read_to_end(&mut err_buf));
        if let Err(e) = fed {
            debug!(error = %e, "http: couldn't feed upload-pack its request");
        }
        match child.wait().await {
            Ok(status) if status.success() => {}
            Ok(status) => warn!(
                status = ?status,
                stderr = %String::from_utf8_lossy(&err_buf),
                "http: git upload-pack failed"
            ),
            Err(e) => warn!(error = %e, "http: waiting for git upload-pack"),
        }
        drop(mirror);
    });
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/x-git-upload-pack-result")],
        Body::from_stream(stdout_chunks(stdout)),
    )
        .into_response())
}

/// `pack` is the push's request body, already spooled by [`spool_body`].
/// The response is buffered: it's only `receive-pack`'s report-status, and
/// the caller needs git's exit before it touches the mirror again anyway.
async fn receive_pack_response(
    ctx: &AppContext,
    name: &str,
    repo_uid: &Uid,
    mirror: &Mirror,
    mut pack: tokio::fs::File,
    (actor, credential): (&str, &Credential),
) -> Result<Response> {
    let child = mirror::spawn_git_subcommand_http(
        ctx,
        "receive-pack",
        mirror::RepoRef { name, uid: repo_uid },
        mirror,
        false,
        Some(actor),
        Some(credential),
    )?;
    observe_commands(mirror, &mut pack).await?;
    let stdout = run_stateless_rpc(child, Some(pack)).await?;
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/x-git-receive-pack-result")],
        stdout,
    )
        .into_response())
}

/// Shows the commands at the start of `pack` to [`PushCommands`] and rewinds
/// it. After the spawn, which clears what the last push left, and before git
/// gets its first byte.
async fn observe_commands(mirror: &Mirror, pack: &mut tokio::fs::File) -> Result<()> {
    let mut commands = PushCommands::new(&mirror.path);
    let mut buf = vec![0; 16 * 1024];
    loop {
        let n = pack.read(&mut buf).await.context("reading the push spool file")?;
        match commands.observe(buf.get(..n).unwrap_or_default()).await? {
            Commands::Reading if n > 0 => {}
            Commands::Reading | Commands::Seen => break,
            Commands::Malformed => return Err(ClientError::BadRequest("line break inside a push command").into()),
        }
    }
    pack.rewind().await.context("rewinding the push spool file")?;
    Ok(())
}

/// A pack request body with its `Content-Encoding` undone as it streams in:
/// git's HTTP client gzips any upload-pack request over 1 KiB (a clone of a
/// repo with many refs, a fetch with many haves), while `git upload-pack`
/// itself only reads the raw protocol. The decoded total is capped
/// ([`ClientError::TooLarge`] past it) whatever the encoding.
pub(super) struct PackBody {
    chunks: axum::body::BodyDataStream,
    gzip: Option<flate2::write::GzDecoder<Vec<u8>>>,
    /// The part of the current body chunk not yet fed to `gzip`.
    pending: Bytes,
    remaining: usize,
}

impl PackBody {
    pub(super) fn from_request(req: Request, max_decoded: usize) -> Result<Self, ClientError> {
        let gzip = match req.headers().get(header::CONTENT_ENCODING).map(|v| v.as_bytes()) {
            None | Some(b"identity") => None,
            Some(b"gzip" | b"x-gzip") => Some(flate2::write::GzDecoder::new(Vec::new())),
            Some(_) => return Err(ClientError::BadRequest("unsupported Content-Encoding")),
        };
        Ok(PackBody {
            chunks: req.into_body().into_data_stream(),
            gzip,
            pending: Bytes::new(),
            remaining: max_decoded,
        })
    }

    /// The next run of decoded bytes; `None` once the body and the decoder
    /// are both drained. Callers stop at the first `Err`.
    async fn next(&mut self) -> Option<Result<Bytes>> {
        let decoded = self.next_decoded().await?;
        Some(decoded.and_then(|bytes| {
            self.remaining = self.remaining.checked_sub(bytes.len()).ok_or(ClientError::TooLarge)?;
            Ok(bytes)
        }))
    }

    async fn next_decoded(&mut self) -> Option<Result<Bytes>> {
        const MALFORMED: ClientError = ClientError::BadRequest("malformed gzip request body");
        const ENDED_EARLY: ClientError = ClientError::BadRequest("request body ended early");
        loop {
            let Some(gzip) = &mut self.gzip else {
                return Some(self.chunks.next().await?.map_err(|_| ENDED_EARLY.into()));
            };
            if self.pending.is_empty() {
                match self.chunks.next().await {
                    None => {
                        let tail = self.gzip.take()?.finish();
                        return Some(tail.map(Bytes::from).map_err(|_| MALFORMED.into()));
                    }
                    Some(Err(_)) => return Some(Err(ENDED_EARLY.into())),
                    Some(Ok(chunk)) => self.pending = chunk,
                }
                continue;
            }
            let step = self.pending.split_to(self.pending.len().min(GZIP_INPUT_STEP));
            if std::io::Write::write_all(gzip, &step).is_err() {
                return Some(Err(MALFORMED.into()));
            }
            let decoded = std::mem::take(gzip.get_mut());
            if !decoded.is_empty() {
                return Some(Ok(Bytes::from(decoded)));
            }
        }
    }
}

/// Copies the request body into git's stdin chunk by chunk, closing stdin
/// at the end so git sees EOF.
async fn feed_stdin(mut body: PackBody, mut stdin: ChildStdin) -> Result<()> {
    while let Some(chunk) = body.next().await {
        stdin.write_all(&chunk?).await.context("writing git stdin")?;
    }
    Ok(())
}

const STDOUT_CHUNK_BYTES: usize = 64 * 1024;

/// git's stdout as a response body stream. Ends at the first read error
/// rather than retrying a pipe that already failed. Fused, because a body
/// adapter in front of this layer (the web UI's compression) may poll once
/// more after the end, and a bare `unfold` panics on that.
fn stdout_chunks(stdout: ChildStdout) -> impl futures::Stream<Item = std::io::Result<Bytes>> {
    futures::stream::unfold(Some(stdout), |state| async move {
        let mut stdout = state?;
        let mut buf = vec![0; STDOUT_CHUNK_BYTES];
        match stdout.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(Bytes::from(buf)), Some(stdout)))
            }
            Err(e) => Some((Err(e), None)),
        }
    })
    .fuse()
}

/// Writes a push's request body to an already-unlinked temp file under
/// `mirrors_root` — on disk next to the mirrors, rather than a `/tmp` that
/// may be a tmpfs and put the pack straight back in RAM — and rewinds it
/// for reading. `body` carries the [`MAX_PACK_BODY_BYTES`] cap (413 past
/// it), so a runaway client can't fill the disk either.
pub(super) async fn spool_body(ctx: &AppContext, mut body: PackBody) -> Result<tokio::fs::File> {
    tokio::fs::create_dir_all(&ctx.mirrors_root)
        .await
        .with_context(|| format!("creating {}", ctx.mirrors_root.display()))?;
    let dir = ctx.mirrors_root.clone();
    let file = tokio::task::spawn_blocking(move || tempfile::tempfile_in(dir))
        .await
        .context("joining the spool file creation")?
        .context("creating the push spool file")?;
    let mut file = tokio::fs::File::from_std(file);
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        file.write_all(&chunk).await.context("writing the push spool file")?;
    }
    file.flush().await.context("flushing the push spool file")?;
    file.rewind().await.context("rewinding the push spool file")?;
    Ok(file)
}

/// Writes `request_body` (if any) to `child`'s stdin, closes it, and reads
/// stdout/stderr to completion — all concurrently, so a large pack in
/// either direction can't deadlock on a full OS pipe buffer while nobody's
/// draining the other end (same reasoning as `ssh.rs`'s `pump_data`/
/// `pump_extended_data` `tokio::join!`, just request/response instead of a
/// persistent channel).
async fn run_stateless_rpc(mut child: Child, request_body: Option<tokio::fs::File>) -> Result<Vec<u8>> {
    let mut stdin = child.stdin.take().context("git stdin")?;
    let mut stdout = child.stdout.take().context("git stdout")?;
    let mut stderr = child.stderr.take().context("git stderr")?;

    let write_fut = async {
        if let Some(mut body) = request_body {
            // Ignored, because git stopping early is reported by its exit
            // status below, with its own stderr.
            let _ = tokio::io::copy(&mut body, &mut stdin).await;
        }
        drop(stdin);
    };
    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let (_, out_res, err_res) = tokio::join!(
        write_fut,
        stdout.read_to_end(&mut out_buf),
        stderr.read_to_end(&mut err_buf),
    );
    out_res.context("reading git stdout")?;
    err_res.context("reading git stderr")?;

    let status = child.wait().await.context("waiting for git --stateless-rpc")?;
    if !status.success() {
        bail!(
            "git --stateless-rpc exited with error: {status:?}: {}",
            String::from_utf8_lossy(&err_buf)
        );
    }
    Ok(out_buf)
}
