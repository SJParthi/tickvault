//! Four groups of tiles for steps the health page did not show: the raw
//! message log, reading messages, the candle saver, and the options the
//! morning run chose. Every figure is already counted by the program; the
//! app's own metrics page carries them, except the last good disk sync, which
//! is read in process. Same rules as the parent module: a figure that cannot
//! be read is grey, never green.

use tickvault_storage::seal_writer_loop::{SEAL_UNWRITTEN_GAUGE, SEALS_SAVED_LAST_MINUTE_GAUGE};
use tickvault_storage::seal_writer_runner::SEAL_MPSC_CAPACITY;
use tickvault_storage::ws_frame_spill::SPILL_CHANNEL_CAPACITY;

use super::{
    ExporterReadings, Light, NOT_REPORTED, SECS_PER_DAY, SECS_PER_MINUTE, Section, Tile, add,
    as_count, group_digits, human_secs, in_any_live_session, label_value, max_into,
    unavailable_tile,
};

// Names published by crates this one does not depend on, or as plain text in
// the storage crate. `test_every_metric_name_read_here_is_published` fails
// when one is renamed at its source.
const LOG_WRITE_ERRORS_METRIC: &str = "tv_ws_frame_spill_write_errors_total";
const LOG_SYNC_ERRORS_METRIC: &str = "tv_wal_fsync_errors_total";
const LOG_QUEUE_PEAK_METRIC: &str = "tv_ws_frame_spill_queue_high_water";
const DRAIN_FRAMES_METRIC: &str = "tv_dhan_feed_drain_frames_total";
const DRAIN_SKIPPED_METRIC: &str = "tv_dhan_feed_unknown_packet_skipped_total";
const DRAIN_LOST_BYTES_METRIC: &str = "tv_dhan_feed_abandoned_bytes_total";
const CONTRACTS_WANTED_METRIC: &str = "tv_dhan_contracts_wanted";
const CONTRACTS_MISSING_METRIC: &str = "tv_dhan_contracts_not_subscribed";
const STOCKS_WITHOUT_PRICE_METRIC: &str = "tv_dhan_contract_underlyings_without_spot";
const STOCKS_WITH_OPTIONS_METRIC: &str = "tv_dhan_contract_stock_option_underlyings";
const LEFT_OUT_FOR_ROOM_METRIC: &str = "tv_dhan_contracts_left_out_for_room";
const INDEX_FUTURES_METRIC: &str = "tv_dhan_contract_index_futures";
const STOCK_FUTURES_METRIC: &str = "tv_dhan_contract_stock_futures";
const COMMODITY_FUTURES_METRIC: &str = "tv_dhan_contract_commodity_futures";
const COMMODITY_OPTIONS_METRIC: &str = "tv_dhan_contract_commodity_options";
const MCX_UNDERLYINGS_WITHOUT_FUTCOM_METRIC: &str =
    "tv_dhan_contract_mcx_underlyings_without_futcom";

/// A good disk sync this recent reads green: the log syncs about once a
/// second while messages arrive.
const LOG_SYNC_GREEN_MAX_SECS: i64 = 30;

/// Older than this during trading, with messages arriving, reads red.
const LOG_SYNC_RED_MIN_SECS: i64 = 300;

/// A missing option reads amber before this time of the IST day (09:30) and
/// red from it on: the morning run is still asking for the last ones before.
const OPTIONS_RED_FROM_SECS_OF_DAY_IST: i64 = 34_200;

/// The metrics-page figures these tiles use. `None` = not on the page.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PipelineReadings {
    log_write_errors: Option<f64>,
    log_sync_errors: Option<f64>,
    log_queue_peak: Option<f64>,
    unreadable: Option<f64>,
    cut_short: Option<f64>,
    size_mismatch: Option<f64>,
    skipped: Option<f64>,
    lost_bytes: Option<f64>,
    candles_last_minute: Option<f64>,
    candles_waiting: Option<f64>,
    contracts_wanted: Option<f64>,
    contracts_missing: Option<f64>,
    stocks_without_price: Option<f64>,
    stocks_with_options: Option<f64>,
    left_out_for_room: Option<f64>,
    index_futures: Option<f64>,
    stock_futures: Option<f64>,
    commodity_futures: Option<f64>,
    commodity_options: Option<f64>,
    mcx_without_futcom: Option<f64>,
}

impl PipelineReadings {
    /// Takes one metrics line; names it does not know are ignored. O(1).
    pub(super) fn take(&mut self, name: &str, labels: &str, value: f64) {
        match name {
            LOG_WRITE_ERRORS_METRIC => add(&mut self.log_write_errors, value),
            LOG_SYNC_ERRORS_METRIC => add(&mut self.log_sync_errors, value),
            LOG_QUEUE_PEAK_METRIC => max_into(&mut self.log_queue_peak, value),
            DRAIN_FRAMES_METRIC => match label_value(labels, "outcome") {
                Some("unparseable") => add(&mut self.unreadable, value),
                Some("truncated") => add(&mut self.cut_short, value),
                Some("length_mismatch") => add(&mut self.size_mismatch, value),
                _ => {}
            },
            DRAIN_SKIPPED_METRIC => add(&mut self.skipped, value),
            DRAIN_LOST_BYTES_METRIC => add(&mut self.lost_bytes, value),
            SEALS_SAVED_LAST_MINUTE_GAUGE => max_into(&mut self.candles_last_minute, value),
            SEAL_UNWRITTEN_GAUGE => max_into(&mut self.candles_waiting, value),
            CONTRACTS_WANTED_METRIC => max_into(&mut self.contracts_wanted, value),
            CONTRACTS_MISSING_METRIC => max_into(&mut self.contracts_missing, value),
            STOCKS_WITHOUT_PRICE_METRIC => max_into(&mut self.stocks_without_price, value),
            STOCKS_WITH_OPTIONS_METRIC => max_into(&mut self.stocks_with_options, value),
            LEFT_OUT_FOR_ROOM_METRIC => max_into(&mut self.left_out_for_room, value),
            INDEX_FUTURES_METRIC => max_into(&mut self.index_futures, value),
            STOCK_FUTURES_METRIC => max_into(&mut self.stock_futures, value),
            COMMODITY_FUTURES_METRIC => max_into(&mut self.commodity_futures, value),
            COMMODITY_OPTIONS_METRIC => max_into(&mut self.commodity_options, value),
            MCX_UNDERLYINGS_WITHOUT_FUTCOM_METRIC => max_into(&mut self.mcx_without_futcom, value),
            _ => {}
        }
    }
}

/// A count that should be 0: green at 0, `bad` above it, grey when absent.
fn zero_is_good(label: &str, exporter: Option<&ExporterReadings>, n: Figure, bad: Light) -> Tile {
    match exporter.map(|e| n(&e.pipeline)) {
        None => unavailable_tile(label),
        Some(None) => Tile::new(label, NOT_REPORTED, Light::Grey),
        Some(Some(n)) => {
            let light = if n <= 0.0 { Light::Green } else { bad };
            Tile::new(label, group_digits(as_count(n)), light)
        }
    }
}

/// Picks one figure out of the readings.
type Figure = fn(&PipelineReadings) -> Option<f64>;

/// Green under a tenth of the room, red from nine tenths, amber between.
fn fill_light(used: u64, room: usize) -> Light {
    let room = u64::try_from(room).unwrap_or(u64::MAX);
    if used < room / 10 {
        Light::Green
    } else if used < room / 10 * 9 {
        Light::Amber
    } else {
        Light::Red
    }
}

/// "N of M", judged by how full the waiting line got.
fn fill_tile(label: &str, exporter: Option<&ExporterReadings>, n: Figure, room: usize) -> Tile {
    match exporter.map(|e| n(&e.pipeline)) {
        None => unavailable_tile(label),
        Some(None) => Tile::new(label, NOT_REPORTED, Light::Grey),
        Some(Some(n)) => {
            let used = as_count(n);
            Tile::new(label, group_digits(used), fill_light(used, room)).with_detail(format!(
                "room for {}",
                group_digits(u64::try_from(room).unwrap_or(u64::MAX))
            ))
        }
    }
}

/// How long ago the raw message log last reached the disk.
fn log_sync_tile(last_sync: Option<i64>, now: i64, trading: bool) -> Tile {
    const LABEL: &str = "Last good save to disk";
    let Some(at) = last_sync else {
        return Tile::new(LABEL, "none yet", Light::Grey)
            .with_detail("nothing has been saved since the app started");
    };
    let age = now.saturating_sub(at).max(0);
    let light = if age <= LOG_SYNC_GREEN_MAX_SECS {
        Light::Green
    } else if !trading {
        // No new messages means nothing to save, so an old save says nothing.
        Light::Grey
    } else if age <= LOG_SYNC_RED_MIN_SECS {
        Light::Amber
    } else {
        Light::Red
    };
    Tile::new(LABEL, format!("{} ago", human_secs(age)), light)
}

/// The raw message log: every message is copied there before anything else.
pub(super) fn message_log_section(
    exporter: Option<&ExporterReadings>,
    last_sync: Option<i64>,
    now_unix_secs: i64,
    trading: bool,
) -> Section {
    Section {
        title: "Raw message copy",
        note: "Every message is copied to a file on disk first, so a crash or a slow database cannot lose it. Counts are since the app started."
            .to_string(),
        tiles: vec![
            zero_is_good("Failed writes", exporter, |p| p.log_write_errors, Light::Red),
            zero_is_good(
                "Failed saves to disk",
                exporter,
                |p| p.log_sync_errors,
                Light::Red,
            ),
            fill_tile(
                "Longest waiting line",
                exporter,
                |p| p.log_queue_peak,
                SPILL_CHANNEL_CAPACITY,
            ),
            log_sync_tile(last_sync, now_unix_secs, trading),
        ],
    }
}

/// Messages the program could not fully read.
pub(super) fn reading_section(exporter: Option<&ExporterReadings>) -> Section {
    Section {
        title: "Reading messages",
        note: "Counts since the app started. The raw copy keeps every message, read or not. One that said a different size than expected was still read."
            .to_string(),
        tiles: vec![
            zero_is_good(
                "Could not be read",
                exporter,
                |p| p.unreadable,
                Light::Amber,
            ),
            zero_is_good("Cut short", exporter, |p| p.cut_short, Light::Amber),
            zero_is_good(
                "Unknown kind, stepped over",
                exporter,
                |p| p.skipped,
                Light::Amber,
            ),
            zero_is_good("Bytes not read", exporter, |p| p.lost_bytes, Light::Amber),
            zero_is_good(
                "Said a different size than expected",
                exporter,
                |p| p.size_mismatch,
                Light::Amber,
            ),
        ],
    }
}

/// Is the candle saver working right now?
pub(super) fn candle_saver_section(
    exporter: Option<&ExporterReadings>,
    ist_now: i64,
    market_open: bool,
) -> Section {
    const SAVED: &str = "Candles saved in the last minute";
    // Two full minutes into live trading (NSE/BSE or MCX), so the first bars
    // have had time to close and be saved.
    let must_be_saving = market_open
        && in_any_live_session(ist_now)
        && in_any_live_session(ist_now - 2 * SECS_PER_MINUTE);
    let saved = match exporter.map(|e| e.pipeline.candles_last_minute) {
        None => unavailable_tile(SAVED),
        Some(None) => Tile::new(SAVED, NOT_REPORTED, Light::Grey),
        Some(Some(n)) => {
            let light = match (n > 0.0, must_be_saving) {
                (true, _) => Light::Green,
                (false, true) => Light::Red,
                (false, false) => Light::Grey,
            };
            Tile::new(SAVED, group_digits(as_count(n)), light)
        }
    };
    Section {
        title: "Candle saver",
        note: "Prices become candles, and this step saves them in the database.".to_string(),
        tiles: vec![
            saved,
            fill_tile(
                "Candles waiting to be saved",
                exporter,
                |p| p.candles_waiting,
                SEAL_MPSC_CAPACITY,
            ),
        ],
    }
}

/// Options the morning run wanted next to the ones it got. Wanted holds only
/// what was chosen: a stock with no price, and an option left out because every
/// connection was full, are in neither of its two numbers, so each keeps the
/// light off green on its own.
pub(super) fn options_section(exporter: Option<&ExporterReadings>, ist_now: i64) -> Section {
    const LABEL: &str = "Options we listen to";
    let tile = match exporter.map(|e| &e.pipeline) {
        None => unavailable_tile(LABEL),
        Some(p) => match p.contracts_missing {
            None => Tile::new(LABEL, NOT_REPORTED, Light::Grey)
                .with_detail("the morning run has not finished asking for them"),
            Some(missing) => {
                let missing = as_count(missing);
                let no_price = p.stocks_without_price.map(as_count);
                let left_out = p.left_out_for_room.map(as_count);
                let mcx_no_fut = p.mcx_without_futcom.map(as_count);
                let light = match (missing, no_price, left_out, mcx_no_fut) {
                    (0, Some(0), Some(0), None | Some(0)) => Light::Green,
                    // Nothing known to be wrong, but not everything is known.
                    (0, None | Some(0), None | Some(0), None | Some(0)) => Light::Grey,
                    _ if ist_now.rem_euclid(SECS_PER_DAY) >= OPTIONS_RED_FROM_SECS_OF_DAY_IST => {
                        Light::Red
                    }
                    _ => Light::Amber,
                };
                let value = match (missing, no_price, left_out, mcx_no_fut, p.contracts_wanted) {
                    // "All wanted" would hide what was never on the list.
                    (0, Some(n @ 1..), ..) => {
                        format!("{} stocks have no options", group_digits(n))
                    }
                    (0, _, Some(n @ 1..), ..) => {
                        format!("{} left out, no room", group_digits(n))
                    }
                    (0, _, _, Some(n @ 1..), _) => {
                        format!("{} MCX without futcom", group_digits(n))
                    }
                    (_, _, _, _, None) => format!("{} missing", group_digits(missing)),
                    (_, _, _, _, Some(wanted)) => {
                        let wanted = as_count(wanted);
                        format!(
                            "{} of {} wanted",
                            group_digits(wanted.saturating_sub(missing)),
                            group_digits(wanted)
                        )
                    }
                };
                let figure = |n: Option<f64>| {
                    n.map_or_else(|| "unknown".to_string(), |n| group_digits(as_count(n)))
                };
                let no_room = left_out.filter(|n| *n > 0).map_or_else(String::new, |n| {
                    format!(" · left out, no room {}", group_digits(n))
                });
                let futures = if p.index_futures.is_some() || p.stock_futures.is_some() {
                    format!(
                        " · futures {} idx / {} stk",
                        figure(p.index_futures),
                        figure(p.stock_futures),
                    )
                } else {
                    String::new()
                };
                let mcx = if p.commodity_futures.is_some()
                    || p.commodity_options.is_some()
                    || p.mcx_without_futcom.is_some()
                {
                    let without_fut = mcx_no_fut.filter(|n| *n > 0).map_or_else(String::new, |n| {
                        format!(" ({} without futcom)", group_digits(n))
                    });
                    format!(
                        " · mcx {} fut / {} opt{without_fut}",
                        figure(p.commodity_futures),
                        figure(p.commodity_options),
                    )
                } else {
                    String::new()
                };
                Tile::new(LABEL, value, light).with_detail(format!(
                    "missing {} · stocks with no price {} of {}{no_room}{futures}{mcx}",
                    group_digits(missing),
                    figure(p.stocks_without_price),
                    figure(p.stocks_with_options),
                ))
            }
        },
    };
    Section {
        title: "Options chosen this morning",
        note: "A stock with no price gets no options, because the program cannot tell which ones are near its price."
            .to_string(),
        tiles: vec![tile],
    }
}

#[cfg(test)]
mod tests {
    use super::super::parse_metrics_text;
    use super::*;

    /// 2026-10-30 09:30:25 IST, as the parent module's tests use.
    const IST_0930_25: i64 = 1_793_352_625;

    const HEALTHY: &str = "\
tv_ws_frame_spill_write_errors_total{stage=\"flush\"} 0
tv_wal_fsync_errors_total 0
tv_ws_frame_spill_queue_high_water 812
tv_dhan_feed_drain_frames_total{outcome=\"folded\"} 9000
tv_dhan_feed_drain_frames_total{outcome=\"unparseable\"} 0
tv_dhan_feed_drain_frames_total{outcome=\"truncated\"} 0
tv_dhan_feed_drain_frames_total{outcome=\"length_mismatch\"} 0
tv_dhan_feed_unknown_packet_skipped_total 0
tv_dhan_feed_abandoned_bytes_total 0
tv_seal_saved_last_minute 41250
tv_seal_unwritten 300
tv_dhan_contracts_wanted 23192
tv_dhan_contracts_not_subscribed 0
tv_dhan_contract_underlyings_without_spot 0
tv_dhan_contract_stock_option_underlyings 208
tv_dhan_contracts_left_out_for_room 0
";

    fn sections(text: &str, ist_now: i64) -> Vec<Section> {
        let readings = parse_metrics_text(text);
        let e = Some(&readings);
        vec![
            message_log_section(e, Some(1_000), 1_002, true),
            reading_section(e),
            candle_saver_section(e, ist_now, true),
            options_section(e, ist_now),
        ]
    }

    fn tile(sections: &[Section], label: &str) -> (String, Light) {
        sections
            .iter()
            .flat_map(|s| &s.tiles)
            .find(|t| t.label == label)
            .map(|t| (t.value.clone(), t.status))
            .unwrap_or_else(|| panic!("no tile {label}"))
    }

    #[test]
    fn test_a_healthy_app_reads_green_on_every_pipeline_tile() {
        for section in sections(HEALTHY, IST_0930_25) {
            for t in &section.tiles {
                assert_eq!(t.status, Light::Green, "{}: {}", t.label, t.value);
            }
        }
    }

    #[test]
    fn test_no_metrics_page_and_an_empty_one_read_grey_never_green() {
        let empty = parse_metrics_text("");
        for exporter in [None, Some(&empty)] {
            for section in [
                message_log_section(exporter, None, 1_002, true),
                reading_section(exporter),
                candle_saver_section(exporter, IST_0930_25, true),
                options_section(exporter, IST_0930_25),
            ] {
                for t in &section.tiles {
                    assert_eq!(t.status, Light::Grey, "{}: {}", t.label, t.value);
                }
            }
        }
    }

    #[test]
    fn test_reading_and_log_counts_leave_green_above_zero() {
        let text = "\
tv_ws_frame_spill_write_errors_total{stage=\"flush\"} 1
tv_ws_frame_spill_write_errors_total{stage=\"write_record\"} 2
tv_wal_fsync_errors_total 4
tv_ws_frame_spill_queue_high_water 524288
tv_dhan_feed_drain_frames_total{outcome=\"length_mismatch\"} 20009
tv_dhan_feed_drain_frames_total{outcome=\"unparseable\"} 5
tv_dhan_feed_drain_frames_total{outcome=\"truncated\"} 6
tv_dhan_feed_unknown_packet_skipped_total 7
tv_dhan_feed_abandoned_bytes_total 8000
";
        let s = sections(text, IST_0930_25);
        assert_eq!(tile(&s, "Failed writes"), ("3".into(), Light::Red));
        assert_eq!(tile(&s, "Failed saves to disk"), ("4".into(), Light::Red));
        assert_eq!(
            tile(&s, "Longest waiting line"),
            ("524,288".into(), Light::Red)
        );
        assert_eq!(
            tile(&s, "Said a different size than expected"),
            ("20,009".into(), Light::Amber)
        );
        assert_eq!(tile(&s, "Could not be read"), ("5".into(), Light::Amber));
        assert_eq!(tile(&s, "Cut short"), ("6".into(), Light::Amber));
        assert_eq!(
            tile(&s, "Unknown kind, stepped over"),
            ("7".into(), Light::Amber)
        );
        assert_eq!(tile(&s, "Bytes not read"), ("8,000".into(), Light::Amber));
    }

    #[test]
    fn test_log_sync_tile_judges_age_only_while_trading() {
        let light = |age: i64, trading| log_sync_tile(Some(1_000), 1_000 + age, trading).status;
        assert_eq!(light(3, true), Light::Green);
        assert_eq!(light(31, true), Light::Amber);
        assert_eq!(light(301, true), Light::Red);
        assert_eq!(light(301, false), Light::Grey, "nothing new to save");
        assert_eq!(log_sync_tile(Some(1_000), 1_065, true).value, "1m 5s ago");
    }

    #[test]
    fn test_candle_saver_is_red_only_when_nothing_is_saved_during_trading() {
        let text = "tv_seal_saved_last_minute 0\ntv_seal_unwritten 60000\n";
        let readings = parse_metrics_text(text);
        let light = |ist, open| candle_saver_section(Some(&readings), ist, open).tiles[0].status;
        assert_eq!(light(IST_0930_25, true), Light::Red);
        // 09:01:25: within 2 minutes of MCX 09:00 open, first bars may not be saved yet.
        assert_eq!(light(IST_0930_25 - 29 * 60, true), Light::Grey);
        // 19:00:25 IST (evening MCX live session): 0 saved candles must be Red, never Grey.
        assert_eq!(light(IST_0930_25 + 9 * 3_600 + 30 * 60, true), Light::Red);
        // 23:31:25 IST on US-DST summer day 2026-10-30 (after 23:30 MCX close): Grey.
        assert_eq!(light(IST_0930_25 + 14 * 3_600 + 60, true), Light::Grey);
        assert_eq!(light(IST_0930_25, false), Light::Grey);
        let waiting = &candle_saver_section(Some(&readings), IST_0930_25, true).tiles[1];
        assert_eq!(waiting.status, Light::Amber);
        assert_eq!(waiting.value, "60,000");
    }

    #[test]
    fn test_wave48_options_section_parses_and_renders_mcx_universe_gauges() {
        // Healthy MCX universe gauges: tile stays green and renders fut/opt counts.
        let healthy_mcx = format!(
            "{HEALTHY}\
tv_dhan_contract_commodity_futures 20\n\
tv_dhan_contract_commodity_options 10\n\
tv_dhan_contract_mcx_underlyings_without_futcom 0\n"
        );
        let ok = options_section(Some(&parse_metrics_text(&healthy_mcx)), IST_0930_25)
            .tiles
            .remove(0);
        assert_eq!(ok.status, Light::Green);
        assert_eq!(ok.value, "23,192 of 23,192 wanted");
        assert_eq!(
            ok.detail,
            "missing 0 · stocks with no price 0 of 208 · mcx 20 fut / 10 opt"
        );

        // Missing MCX futcom underlyings: Amber before 09:30, Red from 09:30, honest value/detail.
        let missing_futcom = format!(
            "{HEALTHY}\
tv_dhan_contract_commodity_futures 18\n\
tv_dhan_contract_commodity_options 8\n\
tv_dhan_contract_mcx_underlyings_without_futcom 2\n"
        );
        let before_0930 =
            options_section(Some(&parse_metrics_text(&missing_futcom)), IST_0930_25 - 60)
                .tiles
                .remove(0);
        assert_eq!(before_0930.status, Light::Amber);
        assert_eq!(before_0930.value, "2 MCX without futcom");
        assert_eq!(
            before_0930.detail,
            "missing 0 · stocks with no price 0 of 208 · mcx 18 fut / 8 opt (2 without futcom)"
        );
        let at_0930 = options_section(Some(&parse_metrics_text(&missing_futcom)), IST_0930_25)
            .tiles
            .remove(0);
        assert_eq!(at_0930.status, Light::Red);
        assert_eq!(at_0930.value, "2 MCX without futcom");
    }

    #[test]
    fn test_options_section_shows_wanted_confirmed_missing_and_unpriced() {
        let text = "\
tv_dhan_contracts_wanted 23192
tv_dhan_contracts_not_subscribed 3181
tv_dhan_contract_underlyings_without_spot 4
tv_dhan_contract_stock_option_underlyings 208
";
        let readings = parse_metrics_text(text);
        let at = |ist| options_section(Some(&readings), ist).tiles.remove(0);
        let after = at(IST_0930_25);
        assert_eq!(after.value, "20,011 of 23,192 wanted");
        assert_eq!(
            after.detail,
            "missing 3,181 · stocks with no price 4 of 208"
        );
        assert_eq!(after.status, Light::Red);
        assert_eq!(at(IST_0930_25 - 60).status, Light::Amber, "before 09:30");
    }

    /// Regression (2026-12-24): the light read only the contracts chosen and
    /// not sent, so a day with whole stocks unpriced, or contracts dropped
    /// because every connection was full, was a green "all wanted".
    #[test]
    fn test_regression_options_tile_is_not_green_when_something_was_never_chosen() {
        let at = |no_price: &str, left_out: &str, ist| {
            let text = format!(
                "tv_dhan_contracts_wanted 20404\ntv_dhan_contracts_not_subscribed 0\n\
                 tv_dhan_contract_stock_option_underlyings 208\n{no_price}\n{left_out}\n"
            );
            options_section(Some(&parse_metrics_text(&text)), ist)
                .tiles
                .remove(0)
        };
        let before = IST_0930_25 - 60;
        let stocks = |n| format!("tv_dhan_contract_underlyings_without_spot {n}");
        let room = |n| format!("tv_dhan_contracts_left_out_for_room {n}");

        let unpriced = at(&stocks(28), &room(0), IST_0930_25);
        assert_eq!(unpriced.status, Light::Red);
        assert_eq!(unpriced.value, "28 stocks have no options");
        assert_eq!(
            unpriced.detail,
            "missing 0 · stocks with no price 28 of 208"
        );
        assert_eq!(at(&stocks(28), &room(0), before).status, Light::Amber);

        let dropped = at(&stocks(0), &room(44), IST_0930_25);
        assert_eq!(dropped.status, Light::Red);
        assert_eq!(dropped.value, "44 left out, no room");
        assert_eq!(
            dropped.detail,
            "missing 0 · stocks with no price 0 of 208 · left out, no room 44"
        );
        assert_eq!(at(&stocks(0), &room(44), before).status, Light::Amber);

        // A figure that cannot be read is grey, never green.
        assert_eq!(at("", &room(0), IST_0930_25).status, Light::Grey);
        assert_eq!(at(&stocks(0), "", IST_0930_25).status, Light::Grey);
        let all = at(&stocks(0), &room(0), IST_0930_25);
        assert_eq!(all.status, Light::Green);
        assert_eq!(all.value, "20,404 of 20,404 wanted");
    }

    #[test]
    fn test_options_section_shows_futures_counts_when_present_without_greying_when_absent() {
        // Absent on an older scrape: tile stays green and detail omits futures.
        let without = options_section(Some(&parse_metrics_text(HEALTHY)), IST_0930_25)
            .tiles
            .remove(0);
        assert_eq!(without.status, Light::Green);
        assert_eq!(without.value, "23,192 of 23,192 wanted");
        assert_eq!(without.detail, "missing 0 · stocks with no price 0 of 208");

        // Both futures gauges present: appended to detail, tile stays green.
        let with_both = format!(
            "{HEALTHY}tv_dhan_contract_index_futures 15\ntv_dhan_contract_stock_futures 1248\n"
        );
        let both = options_section(Some(&parse_metrics_text(&with_both)), IST_0930_25)
            .tiles
            .remove(0);
        assert_eq!(both.status, Light::Green);
        assert_eq!(both.value, "23,192 of 23,192 wanted");
        assert_eq!(
            both.detail,
            "missing 0 · stocks with no price 0 of 208 · futures 15 idx / 1,248 stk"
        );

        // Only one futures gauge present: the other prints "unknown" and tile stays green.
        let with_idx_only = format!("{HEALTHY}tv_dhan_contract_index_futures 12\n");
        let idx_only = options_section(Some(&parse_metrics_text(&with_idx_only)), IST_0930_25)
            .tiles
            .remove(0);
        assert_eq!(idx_only.status, Light::Green);
        assert_eq!(
            idx_only.detail,
            "missing 0 · stocks with no price 0 of 208 · futures 12 idx / unknown stk"
        );
    }

    /// The names are spelled out here because this crate cannot see all of
    /// their publishers. A rename there would turn the tile grey for good.
    #[test]
    fn test_every_metric_name_read_here_is_published() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
        let read = |path: &str| {
            std::fs::read_to_string(format!("{root}/{path}"))
                .unwrap_or_else(|err| panic!("{path}: {err}"))
        };
        for (path, names) in [
            (
                "storage/src/ws_frame_spill.rs",
                &[
                    LOG_WRITE_ERRORS_METRIC,
                    LOG_SYNC_ERRORS_METRIC,
                    LOG_QUEUE_PEAK_METRIC,
                ][..],
            ),
            (
                "app/src/dhan_feed_stack.rs",
                &[
                    DRAIN_FRAMES_METRIC,
                    DRAIN_SKIPPED_METRIC,
                    DRAIN_LOST_BYTES_METRIC,
                ][..],
            ),
            (
                "app/src/dhan_feed_stack/topup_slots.rs",
                &[CONTRACTS_WANTED_METRIC, CONTRACTS_MISSING_METRIC][..],
            ),
            (
                "app/src/dhan_contract_universe.rs",
                &[
                    STOCKS_WITHOUT_PRICE_METRIC,
                    STOCKS_WITH_OPTIONS_METRIC,
                    LEFT_OUT_FOR_ROOM_METRIC,
                    INDEX_FUTURES_METRIC,
                    STOCK_FUTURES_METRIC,
                    COMMODITY_FUTURES_METRIC,
                    COMMODITY_OPTIONS_METRIC,
                    MCX_UNDERLYINGS_WITHOUT_FUTCOM_METRIC,
                ][..],
            ),
        ] {
            let source = read(path);
            for name in names {
                assert!(
                    source.contains(&format!("\"{name}\"")),
                    "{path} no longer publishes {name}"
                );
            }
        }
        let drain = read("app/src/dhan_feed_stack.rs");
        for outcome in ["unparseable", "truncated", "length_mismatch"] {
            assert!(
                drain.contains(&format!("\"outcome\" => \"{outcome}\"")),
                "{outcome}"
            );
        }
    }
}
