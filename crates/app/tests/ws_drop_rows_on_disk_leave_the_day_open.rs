//! A socket-drop row still waiting on local disk keeps both after-close day
//! summaries open (2026-12-25).
//!
//! A row the database did not take leaves the process memory for
//! `data/spill/audit/ws_event_audit`. It has no transaction, so the table's own
//! position reads fully applied and the day query answers without the drop. A
//! day saved in that minute read as fully measured and was never corrected.
//!
//! One test in its own binary: it moves the whole process into a scratch folder.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tickvault_app::feed_scoreboard_boot::run_feed_scoreboard;
use tickvault_app::ws_connection_rollup::run_ws_connection_rollup;
use tickvault_common::config::QuestDbConfig;
use tickvault_storage::audit_spill::AuditSpillTable;

/// 2024-10-04 as days since 1970.
const DAY: u64 = 20_000;
const DAY_START_MICROS: i64 = 20_000 * 86_400 * 1_000_000;

/// Answers one request: every table fully applied, one healthy connection that
/// day, and an empty result for everything else.
fn serve_one(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = Vec::new();
    let mut chunk = [0_u8; 16 * 1024];
    let body_starts = loop {
        if let Some(at) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&request[..body_starts]).into_owned();
    let body_len: usize = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(0);
    while request.len() < body_starts + body_len {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => request.extend_from_slice(&chunk[..n]),
        }
    }
    let target = head.lines().next().unwrap_or("");
    let answer = if target.contains("/settings") {
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
    } else if target.contains("/write") {
        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_owned()
    } else {
        let body = if target.contains("wal_tables") {
            r#"{"dataset":[[1]]}"#.to_owned()
        } else if target.contains("ws_event_audit") {
            let at = DAY_START_MICROS + 9 * 3_600 * 1_000_000;
            format!(r#"{{"dataset":[["dhan","main_feed",0,5,"connected",0,0,{at},"boot"]]}}"#)
        } else {
            r#"{"dataset":[]}"#.to_owned()
        };
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let _ = stream.write_all(answer.as_bytes());
}

fn start_database() -> QuestDbConfig {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve_one(stream));
        }
    });
    QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: port,
        pg_port: 1,
        ilp_port: 1,
    }
}

/// The log lines of this thread.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn has(&self, needle: &str) -> bool {
        String::from_utf8_lossy(&self.0.lock().expect("log")).contains(needle)
    }
}

/// Bite: drop `ws_event_rows_on_disk` from either caller.
#[tokio::test]
async fn test_ws_event_rows_on_disk_leave_both_day_summaries_open() {
    // SAFETY: the only test of this binary, before any HTTP client is built.
    unsafe {
        // Invalid on purpose, so nothing resolves an AWS environment.
        std::env::set_var("TV_ENVIRONMENT", "not a valid env!");
        std::env::set_var("NO_PROXY", "127.0.0.1");
        std::env::set_var("no_proxy", "127.0.0.1");
    }
    let scratch = std::env::temp_dir().join(format!("tv-ws-drop-disk-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).expect("scratch folder");
    std::env::set_current_dir(&scratch).expect("enter the scratch folder");
    let log = Log::default();
    let sink = log.clone();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || sink.clone())
            .finish(),
    );
    let questdb = start_database();

    // One attempt (a past-day run), so nothing here depends on the clock.
    let rolled_up_whole = || async {
        let rows = run_ws_connection_rollup(
            &questdb,
            DAY,
            DAY_START_MICROS * 1_000,
            "select 1 from feed_episode_audit",
            false,
        )
        .await
        .expect("the database answered");
        assert_eq!(rows.len(), 1);
        rows[0].episodes_complete
    };
    assert!(rolled_up_whole().await, "nothing waits on the disk");

    let waiting = AuditSpillTable::WsEventAudit.default_dir();
    std::fs::create_dir_all(&waiting).expect("spill folder");
    std::fs::write(
        waiting.join("00000000000000000001-1-0000000000-1.ilp"),
        b"ws_event_audit x=1i 1\n",
    )
    .expect("a drop the database did not take");
    assert!(!rolled_up_whole().await, "a drop is missing from the day");

    // The same-day scoreboard stops at the same finding: before 16:20 IST it
    // logs it and tries again in five minutes, after it the day is partial.
    let run = run_feed_scoreboard(
        &questdb,
        questdb.http_port,
        DAY,
        "2024-10-04".to_owned(),
        false,
        false,
        true,
        0,
        &[],
        Some((true, false)),
    );
    let found = async {
        while !log.has("ws_events_not_applied") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        _ = run => {}
        () = found => {}
        () = tokio::time::sleep(Duration::from_secs(30)) => {}
    }
    assert!(log.has("ws_events_not_applied"));

    let _ = std::env::set_current_dir(std::env::temp_dir());
    let _ = std::fs::remove_dir_all(&scratch);
}
