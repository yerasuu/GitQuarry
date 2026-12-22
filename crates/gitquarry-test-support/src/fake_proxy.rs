use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};

/// An HTTP proxy on a loopback port that refuses every request with a 502 and
/// keeps its head, for tests of what a process sends through the proxy its
/// environment names. It listens until the test process ends.
pub struct FakeProxy {
    addr: SocketAddr,
    heads: Arc<Mutex<Vec<String>>>,
}

impl FakeProxy {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("binding the fake proxy");
        let addr = listener.local_addr().expect("reading the bound address");
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&heads);
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let mut head = Vec::new();
                let mut chunk = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut chunk) {
                        Ok(n) if n > 0 => head.extend_from_slice(&chunk[..n]),
                        _ => break,
                    }
                }
                // Kept before answering, so a client that got its 502 is
                // already in the list.
                seen.lock().unwrap().push(String::from_utf8_lossy(&head).into_owned());
                let _ = conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        FakeProxy { addr, heads }
    }

    /// The environment that sends every HTTP(S) request of a child process
    /// here, with whatever exceptions this process's own environment has
    /// switched off.
    pub fn env(&self) -> [(&'static str, String); 6] {
        let url = format!("http://{}", self.addr);
        [
            ("HTTP_PROXY", url.clone()),
            ("http_proxy", url.clone()),
            ("HTTPS_PROXY", url.clone()),
            ("https_proxy", url),
            ("NO_PROXY", String::new()),
            ("no_proxy", String::new()),
        ]
    }

    /// The request line and headers of every request that came through.
    pub fn requests(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }
}
