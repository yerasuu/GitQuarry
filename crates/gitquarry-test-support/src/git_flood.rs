//! A git smart-HTTP remote that sends far more than a repository needs.

use crate::git::Work;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// What a [`flooding_remote`] sends too much of.
#[derive(Debug, Clone, Copy)]
pub enum Flood {
    /// This many refs, then the end of the list.
    Refs(usize),
    /// Refs until the client hangs up.
    EndlessRefs,
    /// One ref, and then lines of messages until the client hangs up.
    EndlessMessages,
    /// The same, as one line that never ends.
    EndlessLine,
    /// One ref, this many lines of messages, and then an error.
    MessagesThenError(usize),
}

/// What the remote answers, in the end, when it is asked for a pack.
pub const FLOOD_ERROR: &str = "the disk of the remote is on fire";

/// Serves `flood` for every repository, and returns the base URL.
pub async fn flooding_remote(flood: Flood) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            // Failing to write is the client giving up, which is the point.
            tokio::spawn(async move { answer(socket, flood).await.ok() });
        }
    });
    format!("http://{addr}")
}

/// A remote whose refs all name one commit, which it does send, so that
/// nothing but their number is wrong with it.
pub struct ManyRefs {
    /// Read at every request.
    pub count: AtomicUsize,
    /// What every ref's name starts with.
    pub prefix: String,
    /// Whether it also lists [`refused_refs`]. Read at every request.
    pub refused: AtomicBool,
    /// Whether it also lists [`NOT_UTF8`]. Read at every request.
    pub not_utf8: AtomicBool,
}

/// Branches in Latin-1, which git takes as it does any other name. Decoded with
/// U+FFFD for what can't be read, both are called the same.
const NOT_UTF8: [&[u8]; 2] = [b"refs/heads/caf\xe9", b"refs/heads/caf\xe8"];

impl ManyRefs {
    pub fn new(count: usize, prefix: &str) -> Arc<Self> {
        Arc::new(ManyRefs {
            count: count.into(),
            prefix: prefix.to_string(),
            refused: false.into(),
            not_utf8: false.into(),
        })
    }
}

/// Refs that git lists and fetches but refuses to write, with what they name:
/// a branch that is no commit, one inside another branch, and one whose name
/// is no possible file name.
fn refused_refs(prefix: &str, commit: &str, blob: &str) -> [(String, String); 3] {
    [
        ("refs/heads/a-blob".to_string(), blob.to_string()),
        (format!("{prefix}{:07}/inside", 0), commit.to_string()),
        (format!("refs/heads/{}", "long".repeat(80)), commit.to_string()),
    ]
}

/// Serves `refs` for every repository, and returns the base URL.
pub async fn many_refs_remote(refs: Arc<ManyRefs>) -> String {
    let work = Work::new().await;
    let oid = work.commit(&[("a.txt", "a")], "init").await;
    let blob = crate::git::git(work.path(), &["rev-parse", "HEAD:a.txt"]).await;
    let pack = pack_of(&work).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let listed: Vec<_> = (0..refs.count.load(Ordering::SeqCst))
                .map(|n| (format!("{}{n:07}", refs.prefix), oid.clone()))
                .chain(
                    refused_refs(&refs.prefix, &oid, &blob)
                        .into_iter()
                        .filter(|_| refs.refused.load(Ordering::SeqCst)),
                )
                .map(|(name, oid)| (name.into_bytes(), oid))
                .chain(
                    NOT_UTF8
                        .iter()
                        .filter(|_| refs.not_utf8.load(Ordering::SeqCst))
                        .map(|name| (name.to_vec(), oid.clone())),
                )
                .collect();
            let pack = Arc::clone(&pack);
            tokio::spawn(async move { answer_many_refs(socket, &listed, &pack).await.ok() });
        }
    });
    format!("http://{addr}")
}

async fn pack_of(work: &Work) -> Arc<[u8]> {
    let packs = tempfile::tempdir().unwrap();
    let pack = gitquarry_core::git::pack_all_objects(
        &work.git_dir(),
        packs.path(),
        gitquarry_core::git::PeerFetchLimits::default().max_memory_bytes,
    )
    .await
    .unwrap()
    .unwrap();
    std::fs::read(pack.pack_path).unwrap().into()
}

/// A forge with a branch `main` at `work`'s `HEAD`, which answers every fetch
/// with all of `work`'s objects. Unlike a path, it runs no git of its own next
/// to the one that fetches.
pub async fn work_remote(work: &Work) -> String {
    let head = crate::git::git(work.path(), &["rev-parse", "HEAD"]).await;
    let listed = Arc::new([(b"refs/heads/main".to_vec(), head)]);
    let pack = pack_of(work).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let (listed, pack) = (Arc::clone(&listed), Arc::clone(&pack));
            tokio::spawn(async move { answer_many_refs(socket, &listed[..], &pack).await.ok() });
        }
    });
    format!("http://{addr}")
}

async fn answer_many_refs(mut socket: TcpStream, refs: &[(Vec<u8>, String)], pack: &[u8]) -> std::io::Result<()> {
    let mut answer = Vec::new();
    if start_answer(&mut socket).await? {
        for part in pack.chunks(60_000) {
            answer.extend(packet(&[b"\x01", part].concat()));
        }
    } else {
        for (n, (name, oid)) in refs.iter().enumerate() {
            let capabilities = if n == 0 { "\0side-band-64k ofs-delta" } else { "" };
            answer.extend(packet(
                &[oid.as_bytes(), b" ", name, capabilities.as_bytes(), b"\n"].concat(),
            ));
        }
    }
    answer.extend(b"0000");
    socket.write_all(&answer).await?;
    socket.shutdown().await
}

fn packet(payload: &[u8]) -> Vec<u8> {
    let mut packet = format!("{:04x}", payload.len() + 4).into_bytes();
    packet.extend_from_slice(payload);
    packet
}

fn ref_packet(name: &str) -> Vec<u8> {
    packet(format!("{} refs/heads/{name}\n", "1".repeat(40)).as_bytes())
}

/// Reads a request and starts to answer it, up to where the refs, or the
/// pack's packets, go: `true` if it is the pack.
async fn start_answer(socket: &mut TcpStream) -> std::io::Result<bool> {
    let pack_asked = read_request(socket).await?;
    let kind = if pack_asked { "result" } else { "advertisement" };
    let head =
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/x-git-upload-pack-{kind}\r\n\r\n");
    socket.write_all(head.as_bytes()).await?;
    if pack_asked {
        // Also what answers the empty request git tries the server with
        // before a chunked one: it reads nothing but the status of that.
        socket.write_all(&packet(b"NAK\n")).await?;
    } else {
        socket.write_all(&packet(b"# service=git-upload-pack\n")).await?;
        socket.write_all(b"0000").await?;
    }
    Ok(pack_asked)
}

async fn answer(mut socket: TcpStream, flood: Flood) -> std::io::Result<()> {
    if start_answer(&mut socket).await? {
        return send_messages(&mut socket, flood).await;
    }
    let first = format!("{} refs/heads/a\0side-band-64k ofs-delta\n", "1".repeat(40));
    socket.write_all(&packet(first.as_bytes())).await?;
    let batch = 5000;
    let refs = |from: usize, to: usize| -> Vec<u8> {
        (from..to)
            .flat_map(|n| ref_packet(&format!("branch-{n:012}")))
            .collect()
    };
    let count = match flood {
        Flood::Refs(count) => count,
        Flood::EndlessRefs => {
            // The same ones over and over: git takes in the whole list before it
            // looks at a name, and making new ones is slower than sending them.
            let refs = refs(0, batch);
            loop {
                socket.write_all(&refs).await?;
            }
        }
        Flood::EndlessMessages | Flood::EndlessLine | Flood::MessagesThenError(_) => 0,
    };
    let mut sent = 0;
    while sent < count {
        socket.write_all(&refs(sent, count.min(sent + batch))).await?;
        sent += batch;
    }
    socket.write_all(b"0000").await?;
    socket.shutdown().await
}

async fn send_messages(socket: &mut TcpStream, flood: Flood) -> std::io::Result<()> {
    let line = format!("{}\n", "x".repeat(99));
    let (text, mut packets) = match flood {
        Flood::EndlessLine => ("x".repeat(60_000), usize::MAX),
        Flood::MessagesThenError(lines) => (line, lines),
        Flood::Refs(_) | Flood::EndlessRefs => (line, 0),
        Flood::EndlessMessages => (line.repeat(600), usize::MAX),
    };
    let message = packet(format!("\u{2}{text}").as_bytes());
    while packets > 0 {
        socket.write_all(&message).await?;
        packets -= 1;
    }
    socket
        .write_all(&packet(format!("\u{3}{FLOOD_ERROR}\n").as_bytes()))
        .await?;
    socket.shutdown().await
}

/// Reads one whole request, and tells the one for the pack from the one for
/// the refs. Closing with part of it unread would reset the connection.
async fn read_request(socket: &mut TcpStream) -> std::io::Result<bool> {
    let mut request = Vec::new();
    let head_end = loop {
        if let Some(at) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        if socket.read_buf(&mut request).await? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
    };
    let head = String::from_utf8_lossy(&request[..head_end]).to_ascii_lowercase();
    let body = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |length| length.trim().parse().unwrap());
    // git announces no length for a request over `http.postBuffer`, which a
    // want for each of many refs makes.
    let chunked = head.contains("transfer-encoding: chunked");
    while request.len() < head_end + body || (chunked && !request.ends_with(b"0\r\n\r\n")) {
        if socket.read_buf(&mut request).await? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(head.starts_with("post "))
}
