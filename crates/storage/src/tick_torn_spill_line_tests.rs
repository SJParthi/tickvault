//! A torn spill fragment is never left as a line QuestDB would accept
//! (`TORN_SPILL_LINE_END`, 2026-12-24).

use tickvault_common::feed::Feed;

use super::{SPILL_SYNC_OFF_DRAIN, SPILL_UNSYNCED_ON_DRAIN, spill_failed_ilp};

/// Regression (2026-12-24): a fragment cut after a whole field, or inside
/// the timestamp, was ended with a bare newline and became a line QuestDB
/// accepts: a row stamped with the server's own time, or in 1970. Wherever
/// it is cut, its last token must now be neither a field nor a number.
#[test]
fn test_regression_a_torn_spill_fragment_never_reads_as_a_whole_row() {
    for fragment in [
        "ticks,segment=NSE_FNO,feed=dhan security_id=123i",
        "ticks,segment=NSE_FNO,feed=dhan security_id=123i,ltp=24",
        "ticks,segment=NSE_FNO,feed=dhan security_id=123i,ltp=245.5 ",
        "ticks,segment=NSE_FNO,feed=dhan security_id=123i,ltp=245.5 17000000",
        // Cut inside an escaped space: the first added space joins the name.
        "ticks,segment=IDX_I,feed=dhan,contract=NIFTY\\",
    ] {
        let dir = std::env::temp_dir().join(format!("tv-torn-cut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join(format!("ticks-dhan-{}.ilp", 1_700_000_000 / 3_600));
        std::fs::write(&path, fragment).expect("fragment"); // APPROVED: test
        let next = "ticks second=2i 1700000000000000001";
        let written = spill_failed_ilp(
            &dir,
            format!("{next}\n").as_bytes(),
            Feed::Dhan,
            1_700_000_000,
            SPILL_SYNC_OFF_DRAIN,
        )
        .expect("spill");
        assert_eq!(written, path);
        let text = std::fs::read_to_string(&path).expect("read"); // APPROVED: test
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "`{fragment}`: the next row is on its own line"
        );
        assert_eq!(lines[1], next);
        assert!(lines[0].starts_with(fragment), "the fragment is kept");
        let last = lines[0].rsplit(' ').next().unwrap_or_default();
        assert!(
            last.parse::<i64>().is_err() && !last.contains('='),
            "`{}` could pass for a whole row",
            lines[0]
        );
        let after_escapes = lines[0].replace("\\ ", "");
        assert!(
            after_escapes.contains(' '),
            "`{}` reads as a line of names only",
            lines[0]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Regression (2026-12-24): two threads appending to one hourly file (the
/// drain's inline fallback and the rescue thread) must never read each other's
/// half-done write as a torn fragment, or a marker line is refused by the
/// database and paged as a lost row.
#[test]
fn test_racing_spill_appends_never_add_a_torn_marker() {
    const APPENDS_PER_THREAD: usize = 16;
    let dir = std::env::temp_dir().join(format!("tv-torn-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let line = "ticks,segment=NSE_FNO,feed=dhan ltp=24.5 1700000000000000000\n";
    let payload = line.repeat(8_192);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                for _ in 0..APPENDS_PER_THREAD {
                    spill_failed_ilp(
                        &dir,
                        payload.as_bytes(),
                        Feed::Dhan,
                        1_700_000_000,
                        SPILL_UNSYNCED_ON_DRAIN,
                    )
                    .expect("spill");
                }
            });
        }
    });
    let path = dir.join(format!("ticks-dhan-{}.ilp", 1_700_000_000 / 3_600));
    let text = std::fs::read_to_string(&path).expect("read"); // APPROVED: test
    assert_eq!(text.lines().count(), 2 * APPENDS_PER_THREAD * 8_192);
    assert!(text.lines().all(|got| got == line.trim_end()));
    let _ = std::fs::remove_dir_all(&dir);
}
