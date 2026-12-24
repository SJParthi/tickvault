//! Test-only stand-in for a QuestDB that breaks in the middle of a write.
//!
//! The other test servers answer every request, so they can show a database
//! that is up or one that refuses, never one that stops halfway: a frozen
//! process that took the rows and never answers, or a connection cut while
//! the rows are still being sent. This one does both until
//! [`FaultyQuestDb::heal`], then answers 204 and keeps what it acknowledged.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tickvault_common::config::QuestDbConfig;

/// QuestDB's answer to a row whose type does not match its table.
const REFUSAL: &[u8] = b"HTTP/1.1 400 Bad Request\r\n\
Content-Type: application/json\r\nContent-Length: 18\r\n\r\n{\"code\":\"invalid\"}";
const ACCEPTED: &[u8] = b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n";

/// How the server treats a write until it is healed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    /// Reads the rows and answers 400.
    Refuse,
    /// Reads every row, then never answers. QuestDB may have kept them.
    FreezeAfterBody,
    /// Reads half of the rows, then nothing more and no answer.
    FreezeMidBody,
    /// Reads half of the rows, then closes the connection.
    CutMidBody,
}

struct Shared {
    fault: Fault,
    broken: AtomicBool,
    faults_met: AtomicUsize,
    unanswered: Mutex<Vec<Vec<u8>>>,
    acked: Mutex<Vec<Vec<u8>>>,
}

/// One running server. Its threads end with the test process.
pub(crate) struct FaultyQuestDb {
    port: u16,
    shared: Arc<Shared>,
}

impl FaultyQuestDb {
    /// Starts a server that breaks every write by `fault`.
    pub(crate) fn start(fault: Fault) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let shared = Arc::new(Shared {
            fault,
            broken: AtomicBool::new(true),
            faults_met: AtomicUsize::new(0),
            unanswered: Mutex::new(Vec::new()),
            acked: Mutex::new(Vec::new()),
        });
        let accepting = Arc::clone(&shared);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = Arc::clone(&accepting);
                std::thread::spawn(move || serve(stream, &shared));
            }
        });
        Self { port, shared }
    }

    /// A server that takes every write.
    pub(crate) fn healthy() -> Self {
        let server = Self::start(Fault::Refuse);
        server.heal();
        server
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn config(&self) -> QuestDbConfig {
        QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: self.port,
            pg_port: 1,
            ilp_port: 1,
        }
    }

    /// The database is back: every later write is taken and acknowledged.
    pub(crate) fn heal(&self) {
        self.shared.broken.store(false, Ordering::Release);
    }

    /// Writes that met the fault.
    pub(crate) fn faults_met(&self) -> usize {
        self.shared.faults_met.load(Ordering::Acquire)
    }

    /// Whole write bodies the frozen database read and never answered.
    pub(crate) fn unanswered(&self) -> Vec<Vec<u8>> {
        self.shared.unanswered.lock().expect("unanswered").clone()
    }

    /// Write bodies it acknowledged.
    pub(crate) fn acked(&self) -> Vec<Vec<u8>> {
        self.shared.acked.lock().expect("acked").clone()
    }
}

/// Holds a frozen connection open until the database is back, for at most a
/// minute (longer than any writer waits for an answer).
fn stay_silent(shared: &Shared) {
    for _ in 0..3_000 {
        if !shared.broken.load(Ordering::Acquire) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn serve(stream: std::net::TcpStream, shared: &Shared) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut writer = stream;
    loop {
        let mut request = String::new();
        if reader.read_line(&mut request).unwrap_or(0) == 0 {
            return;
        }
        let mut length = 0_usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap_or(0);
            }
        }
        let broken = shared.broken.load(Ordering::Acquire);
        let half = broken && matches!(shared.fault, Fault::FreezeMidBody | Fault::CutMidBody);
        let mut body = vec![0_u8; if half { length / 2 } else { length }];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        if broken {
            shared.faults_met.fetch_add(1, Ordering::AcqRel);
        }
        let reply = match (broken, shared.fault) {
            (false, _) => {
                shared.acked.lock().expect("acked").push(body);
                ACCEPTED
            }
            (true, Fault::Refuse) => REFUSAL,
            (true, Fault::FreezeAfterBody) => {
                shared.unanswered.lock().expect("unanswered").push(body);
                stay_silent(shared);
                return;
            }
            (true, Fault::FreezeMidBody) => {
                stay_silent(shared);
                return;
            }
            (true, Fault::CutMidBody) => {
                let _ = writer.shutdown(std::net::Shutdown::Both);
                return;
            }
        };
        if writer.write_all(reply).is_err() {
            return;
        }
    }
}

/// Sends one 10-byte write and returns the status line, or the error.
fn post(server: &FaultyQuestDb) -> std::io::Result<String> {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", server.port()))?;
    stream.set_read_timeout(Some(Duration::from_millis(300)))?;
    stream.write_all(b"POST /write HTTP/1.1\r\nContent-Length: 10\r\n\r\n0123456789")?;
    let mut line = String::new();
    match BufReader::new(stream).read_line(&mut line)? {
        0 => Err(std::io::ErrorKind::UnexpectedEof.into()),
        _ => Ok(line),
    }
}

/// The server really does what each fault says; otherwise every test built
/// on it would prove nothing.
#[test]
fn test_faults_met_counts_each_broken_write_and_heal_takes_the_next() {
    for fault in [
        Fault::Refuse,
        Fault::FreezeAfterBody,
        Fault::FreezeMidBody,
        Fault::CutMidBody,
    ] {
        let server = FaultyQuestDb::start(fault);
        assert_eq!(server.config().http_port, server.port());
        let answer = post(&server);
        match fault {
            Fault::Refuse => assert!(answer.expect("answers").contains("400")),
            _ => assert!(answer.is_err(), "{fault:?} must not answer"),
        }
        assert_eq!(server.faults_met(), 1, "{fault:?}");
        let kept = if fault == Fault::FreezeAfterBody {
            vec![b"0123456789".to_vec()]
        } else {
            Vec::new()
        };
        assert_eq!(server.unanswered(), kept, "{fault:?}");
        assert!(server.acked().is_empty(), "{fault:?}");
        server.heal();
        assert!(post(&server).expect("healed").contains("204"), "{fault:?}");
        assert_eq!(server.acked(), vec![b"0123456789".to_vec()], "{fault:?}");
        assert_eq!(server.faults_met(), 1, "{fault:?}");
    }
    assert!(post(&FaultyQuestDb::healthy()).expect("up").contains("204"));
}
