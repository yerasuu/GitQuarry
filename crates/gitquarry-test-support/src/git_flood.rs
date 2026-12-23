//! A git smart-HTTP remote that sends far more than a repository needs.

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

fn packet(payload: &[u8]) -> Vec<u8> {
    let mut packet = format!("{:04x}", payload.len() + 4).into_bytes();
    packet.extend_from_slice(payload);
    packet
}

fn ref_packet(name: &str) -> Vec<u8> {
    packet(format!("{} refs/heads/{name}\n", "1".repeat(40)).as_bytes())
}

async fn answer(mut socket: TcpStream, flood: Flood) -> std::io::Result<()> {
    let pack_asked = read_request(&mut socket).await?;
    let kind = if pack_asked { "result" } else { "advertisement" };
    let head =
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/x-git-upload-pack-{kind}\r\n\r\n");
    socket.write_all(head.as_bytes()).await?;
    if pack_asked {
        socket.write_all(&packet(b"NAK\n")).await?;
        return send_messages(&mut socket, flood).await;
    }
    socket.write_all(&packet(b"# service=git-upload-pack\n")).await?;
    socket.write_all(b"0000").await?;
    let first = format!("{} refs/heads/a\0side-band-64k ofs-delta\n", "1".repeat(40));
    socket.write_all(&packet(first.as_bytes())).await?;
    let count = match flood {
        Flood::Refs(count) => count,
        Flood::EndlessRefs => usize::MAX,
        Flood::EndlessMessages | Flood::EndlessLine | Flood::MessagesThenError(_) => 0,
    };
    let batch = 5000;
    let mut sent = 0;
    while sent < count {
        let refs: Vec<u8> = (sent..count.min(sent + batch))
            .flat_map(|n| ref_packet(&format!("branch-{n:012}")))
            .collect();
        socket.write_all(&refs).await?;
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
    while request.len() < head_end + body {
        if socket.read_buf(&mut request).await? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(head.starts_with("post "))
}
