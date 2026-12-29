//! Writes the day's index membership rows again until the database takes them.
//!
//! The daily build runs right after the morning start, when the database is
//! starting too. Until 2026-12-24 its one try (with a 10 s retry inside) was
//! all: a longer outage, or a table that was not ready in time, and the day's
//! rows were never written unless the app happened to restart that day.
//!
//! The table holds each membership once, as last seen, and its key folds
//! repeats together, so writing the same day again is safe. Writing an EARLIER
//! day over a later one is not (it would move `last_seen_date` back), so a
//! retry ends when its day does.
//!
//! One retry at a time, off the price path. No page.

use std::time::Duration;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_core::instrument::master_csv::JoinOutcome;
use tracing::{error, info};

/// Wait between tries.
const RETRY_EVERY: Duration = Duration::from_secs(60); // APPROVED: named constant

/// A retry of an earlier day ends within one wait of the new day, so a later
/// one queues here instead of being dropped.
static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How a retry ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryEnd {
    Saved,
    DayOver,
}

/// Starts the retry for `date`, whose first try the build already made.
// TEST-EXEMPT: spawns the task; the loop it runs is `retry_until_saved`, tested below against a database that refuses first.
pub(super) fn spawn_constituents_retry(questdb: QuestDbConfig, date: String, outcome: JoinOutcome) {
    drop(tokio::spawn(async move {
        let _running = RUNNING.lock().await;
        retry_until_saved(
            &questdb,
            &date,
            &outcome,
            RETRY_EVERY,
            super::today_ist_date,
        )
        .await;
    }));
}

async fn retry_until_saved(
    questdb: &QuestDbConfig,
    date: &str,
    outcome: &JoinOutcome,
    every: Duration,
    today: impl Fn() -> String,
) -> RetryEnd {
    let mut attempt: u32 = 1;
    loop {
        tokio::time::sleep(every).await;
        if today() != date {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                source = "constituency_day_not_saved",
                date,
                attempt,
                "the database took no index membership rows all day. The day's lists are still \
                 in its mapping file, which the joined/left diary reads"
            );
            return RetryEnd::DayOver;
        }
        attempt = attempt.saturating_add(1);
        if super::persist_constituents(questdb, date, outcome, attempt).await {
            info!(date, attempt, "index membership rows saved on a later try");
            return RetryEnd::Saved;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tickvault_common::types::ExchangeSegment;
    use tickvault_core::instrument::master_csv::ResolvedConstituent;

    const DAY: &str = "2026-12-24";

    fn outcome() -> JoinOutcome {
        JoinOutcome {
            resolved: vec![ResolvedConstituent {
                index_name: "Nifty 50".to_owned(),
                symbol: "RELIANCE".to_owned(),
                isin: "INE002A01018".to_owned(),
                security_id: 2885,
                exchange_segment: ExchangeSegment::NseEquity,
                via_isin: true,
            }],
            unresolved: Vec::new(),
            symbol_fallbacks: Vec::new(),
        }
    }

    /// A database that refuses the first `refused` row writes and takes the
    /// rest; every other request is answered yes. Counts the row writes.
    fn database(refused: usize) -> (QuestDbConfig, Arc<AtomicUsize>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let writes = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&writes);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = Vec::new();
                let mut buf = [0_u8; 16_384];
                let body_at = loop {
                    match stream.read(&mut buf) {
                        Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                        _ => break 0,
                    }
                    if let Some(p) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                };
                let head = String::from_utf8_lossy(&request[..body_at]).to_lowercase();
                let want = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while request.len() < body_at + want {
                    match stream.read(&mut buf) {
                        Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let is_write = head.starts_with("post /write");
                let status = if is_write && seen.fetch_add(1, Ordering::SeqCst) < refused {
                    "400 Bad Request"
                } else if is_write {
                    "204 No Content"
                } else {
                    "200 OK"
                };
                let answer =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                drop(stream.write_all(answer.as_bytes()));
            }
        });
        let config = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: port,
            pg_port: 1,
            ilp_port: 1,
        };
        (config, writes)
    }

    fn open_the_gate() {
        tickvault_storage::index_constituency_persistence::index_constituency_migration_gate()
            .mark_complete();
    }

    /// The build's try is refused and says so; the retry goes on through a
    /// second refusal and stops at the first write the database takes.
    #[tokio::test]
    async fn test_regression_membership_rows_are_written_again_after_a_refused_day() {
        open_the_gate();
        let (questdb, writes) = database(2);
        let day = outcome();
        assert!(
            !super::super::persist_constituents(&questdb, DAY, &day, 1).await,
            "a refused write must not read as saved"
        );
        let end = retry_until_saved(&questdb, DAY, &day, Duration::from_millis(5), || {
            DAY.to_owned()
        })
        .await;
        assert_eq!(end, RetryEnd::Saved);
        assert_eq!(writes.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn test_persist_constituents_says_saved_when_the_database_takes_the_rows() {
        open_the_gate();
        let (questdb, writes) = database(0);
        assert!(super::super::persist_constituents(&questdb, DAY, &outcome(), 1).await);
        assert_eq!(writes.load(Ordering::SeqCst), 1);
    }

    /// Yesterday's rows are never written over today's.
    #[tokio::test]
    async fn test_retry_until_saved_ends_with_its_day() {
        open_the_gate();
        let (questdb, writes) = database(0);
        let end = retry_until_saved(&questdb, DAY, &outcome(), Duration::from_millis(5), || {
            "2026-12-25".to_owned()
        })
        .await;
        assert_eq!(end, RetryEnd::DayOver);
        assert_eq!(writes.load(Ordering::SeqCst), 0);
    }
}
