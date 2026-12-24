#![cfg(test)]
//! A stand-in for QuestDB's HTTP port: reads each whole request, gives one
//! fixed answer, and keeps the bodies.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};

use tickvault_common::config::QuestDbConfig;

pub(crate) struct TestQuestDb {
    pub config: QuestDbConfig,
    bodies: Arc<Mutex<Vec<String>>>,
}

impl TestQuestDb {
    /// Answers every request with `status` (`200 OK`).
    pub(crate) fn answering(status: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&bodies);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                if let Some(body) = read_request(&mut stream) {
                    kept.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(body);
                    let answer = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                    );
                    stream.write_all(answer.as_bytes()).unwrap_or_default();
                }
            }
        });
        Self {
            config: QuestDbConfig {
                host: "127.0.0.1".to_owned(),
                http_port: port,
                pg_port: 1,
                ilp_port: 1,
            },
            bodies,
        }
    }

    /// The body of every request so far, oldest first; empty for a GET.
    pub(crate) fn bodies(&self) -> Vec<String> {
        self.bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The body of one request, read to its stated length.
fn read_request(stream: &mut TcpStream) -> Option<String> {
    let mut got = Vec::new();
    let mut buf = vec![0u8; 65_536];
    loop {
        let n = stream.read(&mut buf).ok().filter(|n| *n > 0)?;
        got.extend_from_slice(&buf[..n]);
        let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |n| n.trim().parse().expect("a length"));
        if got.len() >= end + 4 + length {
            return Some(String::from_utf8_lossy(&got[end + 4..]).into_owned());
        }
    }
}
