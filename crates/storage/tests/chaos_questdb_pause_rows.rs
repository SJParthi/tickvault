//! Every row survives a REAL QuestDB pause exactly once (2026-12-24).
//!
//! `chaos_cascade_triple_failure.rs` pauses the real database but writes only
//! raw frames, and `tick_questdb_down_chaos_tests.rs` drives the tick writer
//! against a closed port. A paused container is neither: it still accepts the
//! connection and may even hold the bytes, then answers nothing until the
//! writer gives up, and can write those same bytes once it wakes. So the rows
//! can land twice, and only the tables' keys stop that.
//!
//! The test writes ticks, repeat quotes, order-book rows and candles through
//! the production writers before, during and after a `docker compose pause`,
//! replays what was rescued to disk with the production replays, and then
//! reads each table back: every row that was written is there, once.
//!
//! Run on 2026-12-24 against QuestDB 9.3.5 frozen with SIGSTOP (what a pause
//! does): with the replay left out, the paused ticks still landed when the
//! database woke, so the replay wrote them a second time and the key folded
//! them, while the paused book rows and candles came back only by the replay.
//!
//! The order-book rescue refuses to write with 16 GiB or less free, by design.
//! On such a host no book row is written during the pause (it could only be
//! lost), a warning says so, and everything else is still checked.
//!
//! Needs the Docker compose stack, so it is `#[ignore]`d; the weekly
//! `chaos-nightly.yml` run includes ignored tests and sets
//! `TV_QDB_REAL_REQUIRED=1`, which turns a missing stack into a failure.
//! Locally:
//!
//! ```text
//! TV_QDB_REAL_HTTP=127.0.0.1:9000 cargo test -p tickvault-storage \
//!     --test chaos_questdb_pause_rows -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;
use tickvault_common::config::QuestDbConfig;
use tickvault_common::feed::Feed;
use tickvault_common::tick_types::ParsedTick;
use tickvault_storage::depth_persistence::{
    DEPTH_KIND_5, DEPTH_SIDE_ASK, DEPTH_SIDE_BID, DEPTH_SPILL_DIR, DepthBookRow, DepthWriter,
    ensure_market_depth_book_table,
};
use tickvault_storage::depth_spill_frame::replay_framed_spill_dir;
use tickvault_storage::seal_writer_runner::SealWriterRunner;
use tickvault_storage::shadow_persistence::ensure_shadow_candle_tables;
use tickvault_storage::tick_ilp::TickIlpEncoder;
use tickvault_storage::tick_persistence::{
    DEPTH_SPILL_MIN_FREE_HEADROOM_BYTES, TICK_SPILL_DIR, TickWriter, ensure_ticks_table,
    spill_free_bytes,
};
use tickvault_storage::tick_spill_replay::{SpillSinkView, replay_spill_dir, write_url};
use tickvault_trading::candles::{BufferedSeal, LiveCandleState, TfIndex};

const COMPOSE_FILE: &str = "deploy/docker/docker-compose.yml";
const SERVICE: &str = "tv-questdb";
/// How long QuestDB may take to answer again, and to apply what it was sent.
const RECOVERY_BUDGET: Duration = Duration::from_secs(90);

/// 2026-05-21, 10:00:00 IST, in IST-epoch seconds: inside the session, so no
/// row is refused by a session gate.
const TEN: u32 = 1_779_321_600 + 36_000;
const IST_OFFSET_SECS: i64 = 19_800;
const NANOS: i64 = 1_000_000_000;
/// No other test writes these ids.
const SID: u64 = 960_001;
const NSE_FNO: u8 = 2;
/// Rows of each kind written before, during and after the pause.
const ROWS: i64 = 50;

fn required() -> bool {
    std::env::var("TV_QDB_REAL_REQUIRED").is_ok_and(|v| v == "1")
}

/// The QuestDB under test, or `None` when none is set and none is required.
fn questdb() -> Option<QuestDbConfig> {
    let addr = std::env::var("TV_QDB_REAL_HTTP").unwrap_or_default();
    if addr.is_empty() {
        assert!(
            !required(),
            "TV_QDB_REAL_REQUIRED=1 but TV_QDB_REAL_HTTP is unset: this test would skip and pass"
        );
        eprintln!("SKIP: set TV_QDB_REAL_HTTP=host:port");
        return None;
    }
    let (host, port) = addr
        .rsplit_once(':')
        .expect("TV_QDB_REAL_HTTP is host:port");
    Some(QuestDbConfig {
        host: host.to_string(),
        http_port: port.parse().expect("a port number"),
        pg_port: 8812,
        ilp_port: 9009,
    })
}

/// `docker compose pause|unpause tv-questdb`.
fn compose(action: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let status = std::process::Command::new("docker")
        .current_dir(root)
        .args(["compose", "-f", COMPOSE_FILE, action, SERVICE])
        .status()
        .expect("docker runs");
    assert!(status.success(), "docker compose {action}: {status}");
}

/// Unpauses on every way out, so a failed assertion does not leave the
/// database frozen for the tests after this one.
struct Paused;

impl Paused {
    fn begin() -> Self {
        compose("pause");
        Self
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        compose("unpause");
    }
}

/// A query's rows, or `None` when QuestDB does not answer it in two seconds.
async fn query(cfg: &QuestDbConfig, sql: &str) -> Option<Vec<Value>> {
    let body: Value = reqwest::Client::new()
        .get(format!("http://{}:{}/exec", cfg.host, cfg.http_port))
        .query(&[("query", sql)])
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    assert!(
        body.get("error").is_none(),
        "QuestDB refused `{sql}`: {body}"
    );
    body.get("dataset").and_then(Value::as_array).cloned()
}

/// Asks until the answer is `want`; the last answer when time runs out.
async fn wait_for(cfg: &QuestDbConfig, sql: &str, want: &[i64]) -> Vec<i64> {
    let started = Instant::now();
    loop {
        let got: Vec<i64> = query(cfg, sql)
            .await
            .and_then(|rows| rows.first().and_then(Value::as_array).cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_i64)
            .collect();
        if got == want || started.elapsed() > RECOVERY_BUDGET {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn tick(seq: i64) -> ParsedTick {
    ParsedTick {
        security_id: SID,
        exchange_segment_code: NSE_FNO,
        last_traded_price: 101.5,
        last_trade_quantity: 1,
        exchange_timestamp: TEN,
        received_at_nanos: (i64::from(TEN) - IST_OFFSET_SECS) * NANOS,
        volume: u32::try_from(seq).expect("small"),
        ..ParsedTick::default()
    }
}

/// The `n`th one-minute bar from 10:00.
fn bar(n: i64) -> BufferedSeal {
    let mut state = LiveCandleState::empty();
    state.bucket_start_ist_secs = TEN + 60 * u32::try_from(n).expect("small");
    state.open = 100.0;
    state.high = 102.0;
    state.low = 99.0;
    state.close = 101.0;
    state.volume = 10;
    state.tick_count = 1;
    BufferedSeal::new(SID, NSE_FNO, TfIndex::M1, state, Feed::Dhan)
}

/// The live writers, each as the app builds it.
struct Writers {
    ticks: TickWriter,
    book: DepthWriter,
    candles: SealWriterRunner,
}

impl Writers {
    fn new(cfg: &QuestDbConfig) -> Self {
        Self {
            ticks: TickWriter::new_with_encoder(cfg, Feed::Dhan, TickIlpEncoder::Own),
            book: DepthWriter::new_book(cfg, Feed::Dhan),
            candles: SealWriterRunner::new_with_encoder(cfg, 1_000, TickIlpEncoder::Own)
                .expect("candle writer"),
        }
    }

    /// Writes rows `first..first + ROWS` of every kind (`book`: order-book rows
    /// too) and flushes. `Ok` when every table took its rows.
    fn write(&mut self, first: i64, book: bool) -> Result<(), String> {
        for seq in first..first + ROWS {
            self.ticks
                .append_tick_with_seq(&tick(seq), seq)
                .expect("tick appended");
            self.ticks
                .append_tick_quote_with_seq(&tick(seq), seq)
                .expect("repeat quote appended");
            let sides = [DEPTH_SIDE_BID, DEPTH_SIDE_ASK];
            for side in sides.into_iter().filter(|_| book) {
                self.book
                    .append_book_row(&DepthBookRow {
                        security_id: i64::try_from(SID).expect("small"),
                        segment: "NSE_FNO",
                        depth_kind: DEPTH_KIND_5,
                        side,
                        prices: &[101.0, 100.5],
                        quantities: &[50.0, 25.0],
                        orders: &[2.0, 1.0],
                        capture_seq: seq,
                        ts_nanos: i64::from(TEN) * NANOS,
                    })
                    .expect("book row appended");
            }
            self.candles
                .sender()
                .try_send(bar(seq))
                .expect("candle queued");
        }
        tokio::task::block_in_place(|| {
            let ticks = self.ticks.flush();
            let book = self.book.flush();
            let now = chrono::Utc::now().timestamp();
            let candles = self.candles.run_one_cycle(now);
            let landed = candles.drain.ring_seals_popped > 0 && candles.drain.flushed_ok;
            match (&ticks, &book, landed) {
                (Ok(()), Ok(()), true) => Ok(()),
                _ => Err(format!("{ticks:?} / {book:?} / candles landed: {landed}")),
            }
        })
    }
}

/// A fresh folder this process works in, so the production spill paths
/// (`data/spill/...`, relative) hold only this run's rows. This file has one
/// test, so nothing else in the process reads the working folder.
fn own_working_folder() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tv-pause-rows-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch folder");
    std::env::set_current_dir(&dir).expect("enter the scratch folder");
    dir
}

fn files_under(dir: &str) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| entries.flatten().count())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker compose stack — run with `cargo test -- --ignored`"]
async fn every_row_written_across_a_real_questdb_pause_lands_exactly_once() {
    let Some(cfg) = questdb() else { return };
    let dir = own_working_folder();
    let free = spill_free_bytes(&dir).unwrap_or(0);
    let book = free > DEPTH_SPILL_MIN_FREE_HEADROOM_BYTES + (1 << 30);
    if !book {
        println!(
            "::warning::{free} bytes free: the order-book rescue refuses to write at or below \
             {DEPTH_SPILL_MIN_FREE_HEADROOM_BYTES}, so this run paused no order-book rows"
        );
    }

    assert!(ensure_ticks_table(&cfg).await, "ticks and tick_quotes");
    assert!(ensure_market_depth_book_table(&cfg).await.is_ensured());
    assert!(ensure_shadow_candle_tables(&cfg).await, "candle tables");

    // Before: everything lands. During: nothing does, and all of it is on
    // disk. After: new rows land again.
    let mut writers = Writers::new(&cfg);
    writers
        .write(1, true)
        .expect("rows written before the pause");
    assert_eq!(files_under(TICK_SPILL_DIR), 0, "nothing to rescue yet");
    {
        let _paused = Paused::begin();
        assert_eq!(
            query(&cfg, "SELECT 1").await,
            None,
            "the pause must stop QuestDB answering, or this test proves nothing"
        );
        let refused = writers.write(1 + ROWS, book);
        assert!(refused.is_err(), "a paused database took the rows");
    }
    let rescued = [TICK_SPILL_DIR, DEPTH_SPILL_DIR].map(|dir| files_under(dir) > 0);
    assert_eq!(rescued, [true, book], "rescued to disk: ticks, book rows");
    assert_eq!(wait_for(&cfg, "SELECT 1", &[1]).await, [1], "QuestDB back");
    // Fresh connections, as after a restart; the candle writer's boot drain
    // reads its own rescued bars back.
    drop(writers);
    let mut writers = Writers::new(&cfg);
    writers
        .write(1 + 2 * ROWS, true)
        .expect("rows written after the pause");
    let candles = tokio::task::block_in_place(|| writers.candles.boot_drain());
    assert_eq!(
        i64::try_from(candles.seals_reingested),
        Ok(ROWS),
        "{candles:?}"
    );

    // The production replays, on a clock three hours on, so the files just
    // written read as closed. `live: false`: the wall clock's market hours do
    // not hold a test's replay back.
    let now = SpillSinkView::current();
    let view = SpillSinkView {
        live: false,
        now_unix_secs: now.now_unix_secs + 3 * 3_600,
        ..now
    };
    let url = write_url(&cfg.host, cfg.http_port);
    let client = reqwest::Client::new();
    let ticks = replay_spill_dir(Path::new(TICK_SPILL_DIR), &url, &client, &view).await;
    let books = replay_framed_spill_dir(Path::new(DEPTH_SPILL_DIR), &url, &client, &view).await;
    for (outcome, any) in [(ticks, true), (books, book)] {
        assert_eq!(outcome.files_replayed > 0, any, "{outcome:?}");
        assert_eq!(
            (
                outcome.files_failed,
                outcome.files_quarantined,
                outcome.lines_set_aside
            ),
            (0, 0, 0),
            "{outcome:?}"
        );
    }

    // Rows, and distinct rows: a lost one lowers the second number, a double
    // one raises the first.
    let total = 3 * ROWS;
    let books = if book { total } else { 2 * ROWS };
    for (table, identity, want) in [
        ("ticks", "capture_seq", [total, total]),
        ("tick_quotes", "capture_seq", [total, total]),
        ("market_depth_book", "capture_seq", [2 * books, books]),
        ("candles_1m", "ts", [total, total]),
    ] {
        let sql = format!(
            "SELECT count(), count_distinct({identity}) FROM {table} \
             WHERE security_id = {SID} AND segment = 'NSE_FNO' AND feed = 'dhan'"
        );
        assert_eq!(wait_for(&cfg, &sql, &want).await, want, "{table}");
    }

    let _ = std::env::set_current_dir(std::env::temp_dir());
    let _ = std::fs::remove_dir_all(&dir);
}
