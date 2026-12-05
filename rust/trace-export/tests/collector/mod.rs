//! A collector on this machine that answers like an OTLP/HTTP one: it reads each request whole and replies 200. The first reply can be held back,
//! which is how a stalled collector looks to the exporter. Every request body is kept so a law can count what arrived.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test helper asserts by panicking")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) struct Collector {
    pub(crate) address: SocketAddr,
    seen: Arc<Mutex<Vec<u8>>>,
}

impl Collector {
    /// `first_reply_after` holds back only the first reply; every later one is immediate.
    pub(crate) fn start(first_reply_after: Duration) -> Collector {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let served = Arc::new(AtomicUsize::new(0));
        let kept = Arc::clone(&seen);
        // Detached on purpose: a law ends with its process, and an accept loop has no other way out.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (kept, served) = (Arc::clone(&kept), Arc::clone(&served));
                std::thread::spawn(move || answer(stream.unwrap(), &kept, &served, first_reply_after));
            }
        });
        Collector { address, seen }
    }

    pub(crate) fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// How many times `needle` appears in everything received (a span's name is written in the body as plain text).
    pub(crate) fn count(&self, needle: &str) -> usize {
        let all = self.seen.lock().unwrap();
        let needle = needle.as_bytes();
        all.windows(needle.len()).filter(|w| *w == needle).count()
    }
}

fn answer(mut stream: TcpStream, kept: &Mutex<Vec<u8>>, served: &AtomicUsize, hold: Duration) {
    let mut got = Vec::new();
    let mut buf = [0u8; 8192];
    let body_start = loop {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            return;
        }
        got.extend_from_slice(buf.get(..n).unwrap());
        let text = String::from_utf8_lossy(&got).to_lowercase();
        let Some(head_end) = text.find("\r\n\r\n") else { continue };
        let length: usize = text.lines().find_map(|l| l.strip_prefix("content-length:")).map_or(0, |v| v.trim().parse().unwrap());
        if got.len() >= head_end + 4 + length {
            break head_end + 4;
        }
    };
    kept.lock().unwrap().extend_from_slice(got.get(body_start..).unwrap());
    if served.fetch_add(1, Ordering::SeqCst) == 0 {
        std::thread::sleep(hold);
    }
    if let Err(e) = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n") {
        // A client that already gave up has nobody to read the reply; say so, do not fail the helper.
        eprintln!("collector: the client left before its reply: {e}");
    }
}
