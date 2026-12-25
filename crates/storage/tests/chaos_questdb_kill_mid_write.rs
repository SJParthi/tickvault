//! Ticks, order books and candles written while the REAL QuestDB freezes and
//! is then killed in the middle of those writes (2026-12-24).
//!
//! The in-process tests (`tick_questdb_down_chaos_tests.rs`,
//! `depth_questdb_down_chaos_tests.rs`, `seal_writer_runner.rs`) break a
//! stand-in server. This one breaks QuestDB itself: `docker compose pause`
//! while batches are being sent, then `kill`, then `start`. Whatever QuestDB
//! kept of a write it never answered, every row must be in its table exactly
//! once after the production replay.
//!
//! `#[ignore]`d: it needs the Docker compose stack and kills its database.
//! The weekly chaos lane (`chaos-nightly.yml`) runs every `chaos_*` file with
//! `--include-ignored` and `TV_QDB_REAL_REQUIRED=1`, which turns a missing
//! stack into a failure. By hand, never against a live database:
//!
//! ```text
//! docker compose -f deploy/docker/docker-compose.yml up -d
//! TV_QDB_REAL_HTTP=127.0.0.1:9000 TV_QDB_REAL_REQUIRED=1 cargo test \
//!     -p tickvault-storage --test chaos_questdb_kill_mid_write -- --ignored --nocapture
//! ```
//!
//! Honest limit: the kill leaves the host up, so what QuestDB had written is
//! still in the kernel's memory. A power cut is not tested here.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::feed::Feed;
use tickvault_common::tick_types::ParsedTick;
use tickvault_storage::depth_persistence::{
    BookEnsureOutcome, DEPTH_KIND_5, DEPTH_SIDE_ASK, DEPTH_SIDE_BID, DEPTH_SPILL_DIR, DepthBookRow,
    DepthWriter, ensure_market_depth_book_table,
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

const DOCKER_COMPOSE_PATH: &str = "deploy/docker/docker-compose.yml";
const QUESTDB_SERVICE: &str = "tv-questdb";
const RECOVERY_BUDGET: Duration = Duration::from_secs(120);

/// 2026-05-21 10:00:00 IST in IST-epoch seconds, inside the session.
const TEN: u32 = 1_779_321_600 + 36_000;
const IST_OFFSET_SECS: i64 = 19_800;
const NANOS: i64 = 1_000_000_000;
/// An instrument no other test of the chaos lane writes.
const SID: u64 = 985_001;

/// One offer: batches per table and rows per batch. Two offers fill the
/// four-deep hand-off queue, so none is turned away.
const BATCHES: usize = 2;
const ROWS: usize = 200;
const SEALS: u32 = 50;

fn required() -> bool {
    std::env::var("TV_QDB_REAL_REQUIRED").is_ok_and(|v| v == "1")
}

fn docker(args: &[&str]) -> std::io::Result<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = std::process::Command::new("docker")
        .current_dir(root)
        .args(["compose", "-f", DOCKER_COMPOSE_PATH])
        .args(args)
        .output()?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(std::io::Error::other(format!(
            "docker compose {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        )))
    }
}

/// SIGKILL. Some Docker versions refuse to kill a paused container; then it
/// is resumed first, for the moment the second command takes.
fn kill_questdb() -> std::io::Result<()> {
    if docker(&["kill", QUESTDB_SERVICE]).is_err() {
        docker(&["unpause", QUESTDB_SERVICE])?;
        docker(&["kill", QUESTDB_SERVICE])?;
    }
    Ok(())
}

/// Leaves the stack running for the next test, whatever happened here.
struct StartAgain;

impl Drop for StartAgain {
    fn drop(&mut self) {
        let _ = docker(&["unpause", QUESTDB_SERVICE]);
        let _ = docker(&["start", QUESTDB_SERVICE]);
    }
}

/// The QuestDB to break, or `None` when no stack runs and none is required.
fn stack() -> Option<QuestDbConfig> {
    let running = docker(&["ps", "--services", "--filter", "status=running"])
        .is_ok_and(|names| names.lines().any(|name| name.trim() == QUESTDB_SERVICE));
    let addr = std::env::var("TV_QDB_REAL_HTTP").unwrap_or_default();
    let Some((host, port)) = addr.rsplit_once(':').filter(|_| running) else {
        assert!(
            !required(),
            "TV_QDB_REAL_REQUIRED=1 but the compose stack is not running (running: {running}) \
             or TV_QDB_REAL_HTTP is not host:port ({addr:?})"
        );
        eprintln!("chaos_questdb_kill_mid_write: skipped, no Docker compose stack");
        return None;
    };
    Some(QuestDbConfig {
        host: host.to_owned(),
        http_port: port.parse().expect("TV_QDB_REAL_HTTP port"),
        pg_port: 8812,
        ilp_port: 9009,
    })
}

/// First cell of a query's answer, or `None` when the database does not say.
async fn cell(cfg: &QuestDbConfig, sql: &str) -> Option<i64> {
    let answer = reqwest::Client::new()
        .get(format!("http://{}:{}/exec", cfg.host, cfg.http_port))
        .timeout(Duration::from_secs(5))
        .query(&[("query", sql)])
        .send()
        .await
        .ok()?;
    let body: serde_json::Value = answer.json().await.ok()?;
    body.get("dataset")?.get(0)?.get(0)?.as_i64()
}

async fn wait_for(cfg: &QuestDbConfig, what: &str, sql: &str, want: i64) {
    let start = Instant::now();
    loop {
        let got = cell(cfg, sql).await;
        if got == Some(want) {
            return;
        }
        assert!(
            start.elapsed() < RECOVERY_BUDGET,
            "{what}: {got:?}, expected {want}, within {RECOVERY_BUDGET:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The three production writers, each on the thread shape the app gives it.
struct Writers {
    ticks: TickWriter,
    books: DepthWriter,
    candles: SealWriterRunner,
    /// Batches the two writer threads have finished, landed or rescued.
    finished: Arc<AtomicUsize>,
    offered: usize,
    next: u32,
    seal_seconds: i64,
    seals_spilled: usize,
}

impl Writers {
    fn start(cfg: &QuestDbConfig) -> Self {
        let finished = Arc::new(AtomicUsize::new(0));
        let (ticks, mut tick_sink, tick_rx) =
            TickWriter::new_with_encoder(cfg, Feed::Dhan, TickIlpEncoder::Own).split_for_offload();
        let done = Arc::clone(&finished);
        std::thread::spawn(move || {
            for mut batch in tick_rx {
                tick_sink.write(&mut batch);
                done.fetch_add(1, Ordering::Release);
            }
        });
        let (books, mut book_sink, book_rx) =
            DepthWriter::new_book(cfg, Feed::Dhan).split_for_offload();
        let done = Arc::clone(&finished);
        std::thread::spawn(move || {
            for mut batch in book_rx {
                book_sink.write(&mut batch);
                done.fetch_add(1, Ordering::Release);
            }
        });
        Self {
            ticks,
            books,
            candles: SealWriterRunner::new_with_encoder(cfg, 4_096, TickIlpEncoder::Own)
                .expect("candle writer"),
            finished,
            offered: 0,
            next: 0,
            seal_seconds: i64::from(TEN),
            seals_spilled: 0,
        }
    }

    /// Hands [`BATCHES`] batches to the tick thread and to the book thread.
    fn offer_ticks_and_books(&mut self) {
        let levels = [100.0, 100.05, 100.1, 100.15, 100.2];
        for _ in 0..BATCHES {
            for _ in 0..ROWS {
                self.next += 1;
                let seq = i64::from(self.next);
                let tick = ParsedTick {
                    security_id: SID,
                    exchange_segment_code: 2,
                    last_traded_price: 100.05,
                    last_trade_quantity: 1,
                    exchange_timestamp: TEN,
                    received_at_nanos: (i64::from(TEN) - IST_OFFSET_SECS) * NANOS,
                    volume: self.next,
                    ..ParsedTick::default()
                };
                self.ticks.append_tick_with_seq(&tick, seq).expect("tick");
                self.books
                    .append_book_row(&DepthBookRow {
                        security_id: SID as i64,
                        segment: "NSE_FNO",
                        depth_kind: DEPTH_KIND_5,
                        side: [DEPTH_SIDE_BID, DEPTH_SIDE_ASK][usize::from(self.next % 2 == 1)],
                        prices: &levels,
                        quantities: &levels,
                        orders: &levels,
                        capture_seq: seq,
                        ts_nanos: i64::from(TEN) * NANOS,
                    })
                    .expect("book row");
            }
            self.ticks.flush().expect("ticks handed off");
            self.books.flush().expect("books handed off");
            assert_eq!(self.ticks.pending() + self.books.pending(), 0, "queued");
            self.offered += 2;
        }
    }

    /// Sends [`SEALS`] new candles and runs the seal writer once. Returns the
    /// seals its replay sent again.
    fn write_candles(&mut self, seals: u32) -> usize {
        for _ in 0..seals {
            self.next += 1;
            let mut state = LiveCandleState::empty();
            state.bucket_start_ist_secs = TEN + self.next;
            (state.open, state.high) = (100.0, 105.0);
            (state.low, state.close) = (99.0, 101.5);
            state.volume = 1_234;
            state.tick_count = 5;
            self.candles
                .sender()
                .try_send(BufferedSeal::new(SID, 2, TfIndex::M1, state, Feed::Dhan))
                .expect("seal queue has room");
        }
        self.seal_seconds += 1;
        let (cycle, replay) = self.candles.run_one_cycle_with_replay(self.seal_seconds);
        assert_eq!(cycle.drain.rescued_to_dlq, 0, "the disk tier refused seals");
        self.seals_spilled += cycle.drain.rescued_to_spill;
        replay.seals_reingested
    }

    /// Waits until both writer threads finished every batch.
    fn settle(&self) {
        let start = Instant::now();
        while self.finished.load(Ordering::Acquire) < self.offered {
            assert!(start.elapsed() < RECOVERY_BUDGET, "a writer thread hangs");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Moves into an empty folder: the spill folders are relative to it.
fn enter_scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tv-qdb-kill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    std::env::set_current_dir(&dir).expect("enter scratch");
    let free = spill_free_bytes(&dir).unwrap_or(0);
    assert!(
        free >= DEPTH_SPILL_MIN_FREE_HEADROOM_BYTES,
        "HOST PRECONDITION UNMET, not a code defect: {free} bytes free, the book spill refuses \
         writes below {DEPTH_SPILL_MIN_FREE_HEADROOM_BYTES}. Free up disk; do NOT lower the floor."
    );
    dir
}

#[test]
#[ignore = "kills the QuestDB of the Docker compose stack; the weekly chaos lane runs it"]
fn chaos_a_real_questdb_killed_in_the_middle_of_writes_loses_and_doubles_no_row() {
    let Some(cfg) = stack() else { return };
    let scratch = enter_scratch();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        assert!(ensure_ticks_table(&cfg).await, "ticks");
        assert_eq!(
            ensure_market_depth_book_table(&cfg).await,
            BookEnsureOutcome::Ensured
        );
        assert!(ensure_shadow_candle_tables(&cfg).await, "candles");
    });
    let mut writers = Writers::start(&cfg);
    let mut candles_sent = i64::from(SEALS);

    // 1. All is well.
    writers.offer_ticks_and_books();
    writers.write_candles(SEALS);
    writers.settle();
    assert_eq!(writers.seals_spilled, 0, "the database took the candles");

    // 2. It freezes, batches go out to it, and it is killed under them.
    let _start_again = StartAgain;
    docker(&["pause", QUESTDB_SERVICE]).expect("pause");
    writers.offer_ticks_and_books();
    std::thread::scope(|scope| {
        let killer = scope.spawn(|| {
            std::thread::sleep(Duration::from_secs(2));
            kill_questdb()
        });
        writers.write_candles(SEALS);
        candles_sent += i64::from(SEALS);
        killer.join().expect("killer thread").expect("kill");
    });
    writers.settle();

    // 3. It is gone; more rows arrive.
    writers.offer_ticks_and_books();
    writers.write_candles(SEALS);
    candles_sent += i64::from(SEALS);
    writers.settle();
    assert_eq!(
        writers.seals_spilled,
        2 * SEALS as usize,
        "every candle of the outage is on disk"
    );

    // 4. It is back, and the production replay runs.
    docker(&["start", QUESTDB_SERVICE]).expect("start");
    runtime.block_on(async {
        wait_for(&cfg, "QuestDB answers again", "SELECT 1", 1).await;
        let mut view = SpillSinkView::current();
        view.live = false;
        view.now_unix_secs += 7_200;
        view.market_data_floor_unix_nanos = None;
        let url = write_url(&cfg.host, cfg.http_port);
        let client = tickvault_storage::http_client::build_probe_client(30).expect("client");
        let ticks = replay_spill_dir(Path::new(TICK_SPILL_DIR), &url, &client, &view).await;
        assert_eq!(
            (ticks.files_failed, ticks.files_quarantined),
            (0, 0),
            "{ticks:?}"
        );
        assert!(
            ticks.bytes_replayed > 0,
            "the outage spilled no tick: {ticks:?}"
        );
        let books = replay_framed_spill_dir(Path::new(DEPTH_SPILL_DIR), &url, &client, &view).await;
        assert_eq!(
            (books.files_failed, books.files_quarantined),
            (0, 0),
            "{books:?}"
        );
        assert!(
            books.bytes_replayed > 0,
            "the outage spilled no book: {books:?}"
        );
    });
    // One live candle a second; the replay starts once it trusts the database.
    let mut replayed = 0;
    for _ in 0..300 {
        replayed += writers.write_candles(1);
        candles_sent += 1;
        if replayed >= writers.seals_spilled {
            break;
        }
    }
    assert_eq!(
        replayed, writers.seals_spilled,
        "every spilled candle was sent"
    );

    // 5. Every row is there, once.
    let rows = i64::try_from(3 * BATCHES * ROWS).expect("small");
    runtime.block_on(async {
        for (table, want) in [
            ("ticks", rows),
            ("market_depth_book", rows),
            ("candles_1m", candles_sent),
        ] {
            // The answer may still grow while QuestDB applies its log, so
            // wait for that first and then count once.
            let behind =
                format!("SELECT sequencerTxn - writerTxn FROM wal_tables() WHERE name = '{table}'");
            wait_for(&cfg, &format!("{table} applied"), &behind, 0).await;
            let count = format!("SELECT count() FROM {table} WHERE security_id = {SID}");
            assert_eq!(cell(&cfg, &count).await, Some(want), "{table}");
        }
    });
    let _ = std::fs::remove_dir_all(scratch);
}
