//! `option_pcr_1m`: puts against calls for every underlying and expiry we
//! listen to, one row a minute of the session.
//!
//! Made from the live option chain (`tickvault_common::option_chain`) and
//! written by the app's `option_chain::history::saved` task. It repeats
//! nothing that is stored elsewhere: the price, open interest and volume of
//! each contract stay in `candles_1m`.
//!
//! `ts` is the start of the minute, IST. `underlying_id` and
//! `underlying_segment` are Dhan's id of the share or index, `segment` the one
//! its options trade in, `underlying` its name as Dhan's file spells it,
//! `expiry_ymd` the expiry as `20261229`.
//!
//! A row is of a name, not of one contract, so there is no `security_id`: next
//! to `segment` it would name another instrument in the daily counts file. That
//! file's line for this table has an empty id.
//!
//! A number that is not known is an empty cell, never 0. The counts say how
//! much of the chain a row was made from: `*_listed` contracts exist,
//! `*_watched` are on our sockets, `*_heard` told us their open interest
//! today, of which `*_blank` reported none. `*_quiet` had sent nothing for over
//! three minutes when the group's newest packet came (`newest_packet_at`), so
//! their numbers may be old. The rules of the three ratios are
//! in `tickvault_common::option_chain::pcr`.
//!
//! ## Size
//!
//! About 230 rows a minute over 390 minutes: some 90,000 rows a day. Written
//! once like that to a scratch QuestDB (9.3.4, 2026-12-24): 232 bytes a row,
//! 21 MB a day, 3.5 MB a day gzipped, before the two `*_quiet` columns (16
//! bytes a row more), and about 0.6 GB more held only by the
//! hour being written (QuestDB opens 16 MB for each column). So under 1 GB for
//! the 15 days kept on the server.
//!
//! ## Schema
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS option_pcr_1m (
//!     ts                   TIMESTAMP,
//!     feed                 SYMBOL,
//!     segment              SYMBOL,
//!     underlying           SYMBOL,
//!     underlying_segment   SYMBOL,
//!     underlying_id        LONG,
//!     expiry_ymd           LONG,
//!     spot                 DOUBLE,
//!     pcr_oi               DOUBLE,
//!     pcr_volume           DOUBLE,
//!     pcr_oi_change        DOUBLE,
//!     call_oi              LONG,
//!     put_oi               LONG,
//!     call_volume          LONG,
//!     put_volume           LONG,
//!     call_oi_change       LONG,
//!     put_oi_change        LONG,
//!     calls_listed         LONG,
//!     puts_listed          LONG,
//!     calls_watched        LONG,
//!     puts_watched         LONG,
//!     calls_heard          LONG,
//!     puts_heard           LONG,
//!     calls_blank          LONG,
//!     puts_blank           LONG,
//!     calls_volume_known   LONG,
//!     puts_volume_known    LONG,
//!     calls_change_known   LONG,
//!     puts_change_known    LONG,
//!     calls_quiet          LONG,
//!     puts_quiet           LONG,
//!     newest_packet_at     TIMESTAMP,
//!     made_at              TIMESTAMP
//! ) timestamp(ts) PARTITION BY HOUR
//!   DEDUP UPSERT KEYS(ts, underlying, expiry_ymd, segment, feed);
//! ```

use anyhow::{Context, Result};
use questdb::ingress::{Buffer, ProtocolVersion, Sender, TimestampNanos};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::feed::Feed;
use tickvault_common::option_chain::{ChainGroup, ChainSnapshot};
use tickvault_common::segment::segment_code_to_str;

use crate::ilp_overflow::MAX_PENDING_ROWS;

/// The table.
pub const OPTION_PCR_1M_TABLE: &str = "option_pcr_1m";
/// DEDUP UPSERT key of [`OPTION_PCR_1M_TABLE`]; the order of its daily export.
pub const DEDUP_KEY_OPTION_PCR_1M: &str = "ts, underlying, expiry_ymd, segment, feed";

const QUESTDB_DDL_TIMEOUT_SECS: u64 = 10;
/// ILP-HTTP request timeout. The caller owns the retry cadence.
const ILP_REQUEST_TIMEOUT_SECS: u64 = 10;
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// `(column, type)` in DDL order.
pub const OPTION_PCR_1M_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("feed", "SYMBOL"),
    ("segment", "SYMBOL"),
    ("underlying", "SYMBOL"),
    ("underlying_segment", "SYMBOL"),
    ("underlying_id", "LONG"),
    ("expiry_ymd", "LONG"),
    ("spot", "DOUBLE"),
    ("pcr_oi", "DOUBLE"),
    ("pcr_volume", "DOUBLE"),
    ("pcr_oi_change", "DOUBLE"),
    ("call_oi", "LONG"),
    ("put_oi", "LONG"),
    ("call_volume", "LONG"),
    ("put_volume", "LONG"),
    ("call_oi_change", "LONG"),
    ("put_oi_change", "LONG"),
    ("calls_listed", "LONG"),
    ("puts_listed", "LONG"),
    ("calls_watched", "LONG"),
    ("puts_watched", "LONG"),
    ("calls_heard", "LONG"),
    ("puts_heard", "LONG"),
    ("calls_blank", "LONG"),
    ("puts_blank", "LONG"),
    ("calls_volume_known", "LONG"),
    ("puts_volume_known", "LONG"),
    ("calls_change_known", "LONG"),
    ("puts_change_known", "LONG"),
    ("calls_quiet", "LONG"),
    ("puts_quiet", "LONG"),
    ("newest_packet_at", "TIMESTAMP"),
    ("made_at", "TIMESTAMP"),
];

/// Every statement of the ensure: `CREATE`, one `ADD COLUMN IF NOT EXISTS` per
/// column, `DEDUP ENABLE`. Never a drop. Pure.
#[must_use]
pub fn option_pcr_1m_ddl_statements() -> Vec<String> {
    // O(1) EXEMPT: begin — cold DDL build over a fixed column list
    let cols = OPTION_PCR_1M_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = vec![format!(
        "CREATE TABLE IF NOT EXISTS {OPTION_PCR_1M_TABLE} ({cols}) timestamp(ts) \
         PARTITION BY HOUR DEDUP UPSERT KEYS({DEDUP_KEY_OPTION_PCR_1M});"
    )];
    out.extend(OPTION_PCR_1M_COLUMNS.iter().skip(1).map(|(col, ty)| {
        format!("ALTER TABLE {OPTION_PCR_1M_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty};")
    }));
    out.push(format!(
        "ALTER TABLE {OPTION_PCR_1M_TABLE} DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_OPTION_PCR_1M});"
    ));
    // O(1) EXEMPT: end
    out
}

/// Ensures the table (idempotent, self-healing). The caller sends no row until
/// it succeeds, so a write can never create the table without its DEDUP key.
/// Stops at the first refusal.
///
/// # Errors
/// QuestDB is unreachable or refused a statement.
// TEST-EXEMPT: live-QuestDB DDL runner; the statements and the unreachable path are tested below.
pub async fn ensure_option_pcr_1m_table(questdb_config: &QuestDbConfig) -> Result<()> {
    let base_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let client =
        crate::http_client::build_probe_client(QUESTDB_DDL_TIMEOUT_SECS).context("client")?;
    for ddl in &option_pcr_1m_ddl_statements() {
        let response = client
            .get(&base_url)
            .query(&[("query", ddl.as_str())])
            .send()
            .await
            .context("table statement request")?;
        if let Err(rej) = crate::http_client::check_questdb_ddl_response(response).await {
            anyhow::bail!("option_pcr_1m DDL rejected ({rej}) for: {ddl}");
        }
    }
    Ok(())
}

/// ILP-over-HTTP writer. Cold: one request a minute, off the price path.
pub struct OptionPcrWriter {
    sender: Option<Sender>,
    buffer: Buffer,
    pending: usize,
}

impl OptionPcrWriter {
    /// Production constructor. The HTTP sender connects lazily.
    ///
    /// # Errors
    /// The database address cannot be used.
    pub fn new(config: &QuestDbConfig) -> Result<Self> {
        crate::ilp_overflow::register_overflow_baseline(OPTION_PCR_1M_TABLE);
        let sender = Sender::from_conf(format!(
            "http::addr={}:{};protocol_version=1;retry_timeout=0;request_timeout={};",
            config.host,
            config.http_port,
            ILP_REQUEST_TIMEOUT_SECS * 1_000
        ))
        .context("database address")?;
        Ok(Self {
            buffer: sender.new_buffer(),
            sender: Some(sender),
            pending: 0,
        })
    }

    /// Disconnected writer with an empty buffer, for tests.
    #[must_use]
    // TEST-EXEMPT: test helper, exercised by the append tests below.
    pub fn for_test() -> Self {
        Self {
            sender: None,
            buffer: Buffer::new(ProtocolVersion::V1),
            pending: 0,
        }
    }

    /// Rows appended and not yet sent.
    #[must_use]
    // TEST-EXEMPT: accessor, exercised by the append tests below.
    pub const fn pending(&self) -> usize {
        self.pending
    }

    /// Appends one row a group of `picture`. O(groups).
    ///
    /// # Errors
    /// Nothing is added once [`MAX_PENDING_ROWS`] rows wait (more than a day
    /// of them). Propagates ILP buffer errors; the row at fault is taken back
    /// out.
    pub fn append_picture(&mut self, picture: &ChainSnapshot) -> Result<()> {
        let next_pending = self
            .pending
            .checked_add(picture.groups.len())
            .filter(|&total| total <= MAX_PENDING_ROWS)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{MAX_PENDING_ROWS} rows bound exceeded ({} pending + {} incoming); \
                     this minute is left out",
                    self.pending,
                    picture.groups.len()
                )
            })?;
        if picture.groups.is_empty() {
            return Ok(());
        }
        self.buffer.set_marker().context("set_marker")?;
        for group in &picture.groups {
            if let Err(err) = put_row(&mut self.buffer, picture, group) {
                crate::audit_spill::rewind_ilp_buffer_after_error(
                    &mut self.buffer,
                    &mut self.pending,
                    None,
                );
                return Err(anyhow::Error::new(err).context("option pcr row"));
            }
        }
        self.buffer.clear_marker();
        self.pending = next_pending;
        Ok(())
    }

    /// Sends the buffered rows as one request.
    ///
    /// # Errors
    /// `Err` when disconnected or refused; the rows stay buffered.
    pub fn flush(&mut self) -> Result<()> {
        if self.pending == 0 {
            return Ok(());
        }
        let sent = match self.sender.as_mut() {
            Some(sender) => sender.flush(&mut self.buffer).map_err(anyhow::Error::new),
            None => Err(anyhow::anyhow!("no ILP sender")),
        };
        if let Err(err) = sent {
            let dropped = crate::ilp_overflow::discard_if_overflowing(
                &mut self.buffer,
                &mut self.pending,
                OPTION_PCR_1M_TABLE,
            );
            return Err(err.context(crate::ilp_overflow::flush_failure_context(
                "option pcr flush",
                dropped,
            )));
        }
        self.pending = 0;
        Ok(())
    }
}

/// Writes one group's row; a number that is not known writes no cell.
fn put_row(
    buffer: &mut Buffer,
    picture: &ChainSnapshot,
    group: &ChainGroup,
) -> questdb::Result<()> {
    let p = &group.pcr;
    let clean_underlying = tickvault_common::sanitize::sanitize_ilp_symbol(&group.underlying);
    let underlying = if clean_underlying.is_empty() {
        "n/a"
    } else {
        clean_underlying.as_ref()
    };
    buffer
        .table(OPTION_PCR_1M_TABLE)?
        .symbol("feed", Feed::Dhan.as_str())?
        .symbol("segment", segment_code_to_str(group.option_segment))?
        .symbol("underlying", underlying)?;
    if let Some((_, segment)) = group.underlying_key {
        buffer.symbol("underlying_segment", segment_code_to_str(segment))?;
    }
    buffer.column_i64("expiry_ymd", i64::from(group.expiry_ymd))?;
    let ratios = [
        ("spot", group.spot_paise.map(rupees)),
        ("pcr_oi", p.by_open_interest()),
        ("pcr_volume", p.by_volume()),
        ("pcr_oi_change", p.by_open_interest_change()),
    ];
    for (name, value) in ratios {
        if let Some(value) = value.filter(|v| v.is_finite()) {
            buffer.column_f64(name, value)?;
        }
    }
    let count = |n: Option<u64>| n.and_then(|n| i64::try_from(n).ok());
    let ((call_oi, put_oi), (call_volume, put_volume)) = (p.open_interest(), p.volume());
    let (call_change, put_change) = p.open_interest_change();
    let id = group.underlying_key.map(|key| key.0);
    let known = |n: u32| Some(i64::from(n));
    let numbers = [
        ("underlying_id", count(id)),
        ("call_oi", count(call_oi)),
        ("put_oi", count(put_oi)),
        ("call_volume", count(call_volume)),
        ("put_volume", count(put_volume)),
        ("call_oi_change", call_change),
        ("put_oi_change", put_change),
        ("calls_listed", known(p.calls_listed)),
        ("puts_listed", known(p.puts_listed)),
        ("calls_watched", known(p.calls)),
        ("puts_watched", known(p.puts)),
        ("calls_heard", known(p.calls_heard)),
        ("puts_heard", known(p.puts_heard)),
        ("calls_blank", known(p.calls_blank)),
        ("puts_blank", known(p.puts_blank)),
        ("calls_volume_known", known(p.calls_volume_known)),
        ("puts_volume_known", known(p.puts_volume_known)),
        ("calls_change_known", known(p.calls_change_known)),
        ("puts_change_known", known(p.puts_change_known)),
        ("calls_quiet", known(p.calls_quiet)),
        ("puts_quiet", known(p.puts_quiet)),
    ];
    for (name, value) in numbers {
        if let Some(value) = value {
            buffer.column_i64(name, value)?;
        }
    }
    if let Some(at) = p.newest_ist_ns {
        buffer.column_ts("newest_packet_at", TimestampNanos::new(at))?;
    }
    buffer
        .column_ts("made_at", TimestampNanos::new(picture.built_ist_ns))?
        .at(TimestampNanos::new(
            picture.minute_ist_secs.saturating_mul(NANOS_PER_SEC),
        ))
}

fn rupees(paise: i64) -> f64 {
    // APPROVED: a price in paise is far below 2^53, so this is exact.
    paise as f64 / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_questdb::TestQuestDb;
    use std::sync::Arc;
    use tickvault_common::contract_clock::DerivativeKind;
    use tickvault_common::option_chain::Unknown;
    use tickvault_common::option_chain::pcr::Pcr;

    fn picture(pcr: Pcr, key: Option<(u64, u8)>, spot: Option<i64>) -> ChainSnapshot {
        ChainSnapshot {
            minute_ist_secs: 1_000,
            built_ist_ns: 1_062 * NANOS_PER_SEC,
            since_ist_ns: None,
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: vec![ChainGroup {
                underlying: Arc::from("M&M"),
                underlying_key: key,
                option_segment: 2,
                kind: DerivativeKind::Stock,
                expiry_ymd: 20_261_229,
                ends_ist_secs: Err(Unknown::NoClosingTime),
                spot_paise: spot,
                spot_trade_ist_secs: None,
                at_the_money_paise: Err(Unknown::NoSpot),
                strikes_listed: 1,
                contracts_listed: 2,
                contracts_watched: 2,
                pcr,
                history: Arc::from([]),
                rows: 0..0,
            }],
            rows: Vec::new(),
        }
    }

    fn full() -> Pcr {
        Pcr {
            call_open_interest: 1_000,
            put_open_interest: 1_250,
            call_volume: 100,
            put_volume: 50,
            call_open_interest_change: 40,
            put_open_interest_change: -10,
            calls_listed: 2,
            puts_listed: 2,
            calls: 1,
            calls_heard: 1,
            puts: 1,
            puts_heard: 1,
            calls_blank: 0,
            puts_blank: 0,
            calls_volume_known: 1,
            puts_volume_known: 1,
            calls_change_known: 1,
            puts_change_known: 1,
            calls_quiet: 0,
            puts_quiet: 1,
            newest_ist_ns: Some(1_061 * NANOS_PER_SEC),
        }
    }

    fn text(w: &OptionPcrWriter) -> String {
        String::from_utf8(w.buffer.as_bytes().to_vec()).unwrap_or_default()
    }

    #[test]
    fn test_option_pcr_1m_ddl_statements_self_heal_and_never_drop() {
        let all = option_pcr_1m_ddl_statements();
        assert_eq!(all.len(), 1 + (OPTION_PCR_1M_COLUMNS.len() - 1) + 1);
        assert!(all[0].starts_with("CREATE TABLE IF NOT EXISTS option_pcr_1m (ts TIMESTAMP, "));
        assert!(all[0].ends_with(
            "timestamp(ts) PARTITION BY HOUR \
             DEDUP UPSERT KEYS(ts, underlying, expiry_ymd, segment, feed);"
        ));
        assert!(all.iter().all(|s| !s.to_uppercase().contains("DROP")));
        // The header's schema is the one that runs.
        let doc = include_str!("option_pcr_persistence.rs");
        for (name, ty) in OPTION_PCR_1M_COLUMNS {
            assert!(
                doc.lines().any(|l| {
                    let mut words = l.trim_start_matches("//!").split_whitespace();
                    words.next() == Some(*name)
                        && words.next().map(|w| w.trim_end_matches(',')) == Some(*ty)
                }),
                "{name} {ty} is not in the header"
            );
        }
        for part in DEDUP_KEY_OPTION_PCR_1M.split(", ") {
            assert!(OPTION_PCR_1M_COLUMNS.iter().any(|(c, _)| *c == part));
        }
    }

    #[test]
    fn test_append_picture_writes_every_column_of_a_full_row() {
        let mut w = OptionPcrWriter::for_test();
        w.append_picture(&picture(full(), Some((2_031, 1)), Some(312_345)))
            .expect("appended");
        assert_eq!(w.pending(), 1);
        let line = text(&w);
        assert!(
            line.starts_with(
                "option_pcr_1m,feed=dhan,segment=NSE_FNO,underlying=M&M,underlying_segment=NSE_EQ "
            ),
            "{line}"
        );
        for part in [
            "underlying_id=2031i",
            "expiry_ymd=20261229i",
            "spot=3123.45",
            "pcr_oi=1.25",
            "pcr_volume=0.5",
            "call_oi=1000i",
            "put_oi_change=-10i",
            "calls_listed=2i",
            "calls_watched=1i",
            "puts_quiet=1i",
        ] {
            assert!(line.contains(part), "{part} not in {line}");
        }
        assert!(!line.contains("pcr_oi_change"), "a fall is not a ratio");
        assert!(line.ends_with(" 1000000000000\n"), "{line}");
        // Every column but the ratio left out is there, and no other.
        let names: Vec<&str> = OPTION_PCR_1M_COLUMNS.iter().map(|(c, _)| *c).collect();
        for name in names
            .iter()
            .filter(|n| !["ts", "pcr_oi_change"].contains(n))
        {
            assert!(line.contains(&format!("{name}=")), "{name} not written");
        }
        let cells = line.replace(' ', ",");
        for cell in cells.split(',').filter_map(|c| c.split_once('=')) {
            assert!(names.contains(&cell.0), "{} is not a column", cell.0);
        }
    }

    #[test]
    fn test_append_picture_leaves_unknown_numbers_out() {
        let mut w = OptionPcrWriter::for_test();
        let nothing = Pcr {
            calls_listed: 2,
            puts_listed: 2,
            ..Pcr::default()
        };
        w.append_picture(&picture(nothing, None, None))
            .expect("appended");
        let line = text(&w);
        for name in [
            "underlying_id",
            "underlying_segment",
            "spot",
            "pcr_",
            "call_oi",
            "put_oi",
            "call_volume",
            "newest_packet_at",
        ] {
            assert!(!line.contains(&format!("{name}=")), "{name} in {line}");
        }
        assert!(line.contains("calls_heard=0i"), "a count is a real 0");
    }

    #[test]
    fn test_flush_keeps_the_rows_when_it_cannot_send() {
        let mut w = OptionPcrWriter::for_test();
        w.flush().expect("nothing to send");
        w.append_picture(&picture(full(), None, Some(1)))
            .expect("appended");
        assert!(w.flush().is_err());
        assert_eq!(w.pending(), 1);
        w.pending = MAX_PENDING_ROWS;
        assert!(w.append_picture(&picture(full(), None, None)).is_err());
        assert!(w.flush().is_err());
        assert_eq!(w.pending(), 0, "bounded");
    }

    #[test]
    fn test_append_picture_takes_a_refused_row_back_out() {
        let mut w = OptionPcrWriter::for_test();
        w.append_picture(&picture(full(), None, None))
            .expect("appended");
        let held = w.buffer.len();
        let mut before_1970 = picture(full(), None, None);
        before_1970.minute_ist_secs = -1;
        assert!(w.append_picture(&before_1970).is_err());
        assert_eq!((w.pending(), w.buffer.len()), (1, held));
    }

    #[tokio::test]
    async fn test_ensure_then_flush_sends_the_rows_and_a_refusal_keeps_them() {
        let db = TestQuestDb::answering("200 OK");
        ensure_option_pcr_1m_table(&db.config).await.expect("ready");
        let statements = db.bodies().len();
        assert_eq!(statements, option_pcr_1m_ddl_statements().len());
        let refusing = TestQuestDb::answering("400 Bad Request");
        let err = ensure_option_pcr_1m_table(&refusing.config)
            .await
            .expect_err("refused");
        assert!(err.to_string().contains("status 400"), "{err}");
        let send = |config: QuestDbConfig| {
            tokio::task::spawn_blocking(move || {
                let mut w = OptionPcrWriter::new(&config).expect("an address");
                w.append_picture(&picture(full(), None, Some(1)))
                    .expect("appended");
                (w.flush().is_ok(), w.pending())
            })
        };
        assert_eq!(send(db.config.clone()).await.expect("joined"), (true, 0));
        assert!(db.bodies()[statements].starts_with("option_pcr_1m,feed=dhan,"));
        let kept = send(refusing.config.clone()).await.expect("joined");
        assert_eq!(kept, (false, 1));
    }

    #[test]
    fn test_rupees_is_exact_at_the_edges() {
        assert_eq!(rupees(5).to_bits(), 0.05_f64.to_bits());
        assert_eq!(rupees(2_400_050).to_bits(), 24_000.5_f64.to_bits());
    }

    #[tokio::test]
    async fn test_new_then_ensure_option_pcr_1m_table_with_no_database() {
        let config = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        assert!(OptionPcrWriter::new(&config).is_ok_and(|w| w.pending() == 0));
        assert!(ensure_option_pcr_1m_table(&config).await.is_err());
    }
}
