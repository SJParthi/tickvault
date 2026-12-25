//! Keeps the day's decode counts across a restart (2026-12-24).
//!
//! [`crate::decode_day_tally`] counts in memory, so a restart in the session
//! used to lose the earlier part of the day. Its sums are written to one small
//! file about once a minute and once when the frame drain ends, and read back
//! at start.
//!
//! The file is one line, `v1 <day> <the ten numbers> <crc32 hex>`: a temp file,
//! synced, then renamed over the old one. A damaged line is refused whole and
//! the day starts at zero.
//!
//! ## Where it runs
//!
//! Its own `tv-decode-day` thread, plus one write as the drain ends. Never on
//! the frame path, which pays nothing for it.
//!
//! ## Honest limits
//!
//! - A crash loses the counts since the last save (about a minute). Messages
//!   re-read from the safe log are not counted, so they do not fill it.
//! - The folder is not synced after the rename, so a power cut can leave the
//!   line saved a minute earlier.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use tickvault_common::error_code::ErrorCode;
use tracing::{error, info, warn};

use crate::decode_day_tally::{
    DECODE_COUNT_FIELDS, DecodeCounts, DecodeDayTally, decode_day_tally,
};
use crate::off_worker::off_worker;
use crate::ws_frame_spill::crc32_ieee_of;

/// The production file, under the working directory like the other state files.
pub const DECODE_DAY_FILE_PATH: &str = "data/state/decode-day.counts";

/// Seconds between saves.
const SAVE_EVERY_SECS: u64 = 60;

/// First word of the line.
const RECORD_VERSION: &str = "v1";

/// Hex digits of the checksum.
const CRC_HEX_LEN: usize = 8;

/// The line for `day`.
fn to_line(day: i64, counts: &DecodeCounts) -> String {
    let numbers = counts.values().map(|n| n.to_string()).join(" ");
    let body = format!("{RECORD_VERSION} {day} {numbers}");
    let crc = crc32_ieee_of(&[body.as_bytes()]);
    format!("{body} {crc:08x}\n")
}

/// Reads [`to_line`] back; `None` for anything it did not write.
fn parse(text: &str) -> Option<(i64, DecodeCounts)> {
    let (body, crc) = text.strip_suffix('\n')?.rsplit_once(' ')?;
    if crc.len() != CRC_HEX_LEN
        || u32::from_str_radix(crc, 16).ok()? != crc32_ieee_of(&[body.as_bytes()])
    {
        return None;
    }
    let mut words = body.split(' ');
    if words.next()? != RECORD_VERSION {
        return None;
    }
    let day = words.next()?.parse().ok()?;
    let mut values = [0_u64; DECODE_COUNT_FIELDS];
    for value in &mut values {
        *value = words.next()?.parse().ok()?;
    }
    words
        .next()
        .is_none()
        .then(|| (day, DecodeCounts::from_values(values)))
}

/// What the last save did.
#[derive(Debug, Default)]
struct Saved {
    /// The day and sums on disk, once this process wrote them.
    last: Option<(i64, DecodeCounts)>,
    failing: bool,
}

/// Whether `counts` of `day` should replace what was `last` written. Not when
/// nothing changed. Not when a number of the same day went DOWN either: a
/// day's sums only grow, so that is the drain clearing them for the next day
/// at midnight, read halfway, and the finished day must keep its full line.
fn worth_saving(last: Option<(i64, DecodeCounts)>, day: i64, counts: &DecodeCounts) -> bool {
    match last {
        Some((saved_day, saved)) if saved_day == day => {
            let (now, before) = (counts.values(), saved.values());
            now != before && now.iter().zip(&before).all(|(n, b)| n >= b)
        }
        _ => true,
    }
}

/// One tally and the file that holds it.
#[derive(Debug)]
pub struct DecodeDayFile<'t> {
    path: PathBuf,
    tally: &'t DecodeDayTally,
    saved: Mutex<Saved>,
}

impl<'t> DecodeDayFile<'t> {
    /// Hands `tally` what the file at `path` holds (nothing when there is no
    /// file or its line is damaged). One small read, cold.
    #[must_use]
    pub fn open(path: PathBuf, tally: &'t DecodeDayTally) -> Self {
        match std::fs::read_to_string(&path) {
            Ok(text) => match parse(&text) {
                Some((day, counts)) => {
                    let taken = tally.restore(day, counts);
                    info!(
                        day,
                        messages = counts.messages,
                        taken,
                        "decode counts of an earlier process read back"
                    );
                }
                None => warn!(
                    path = %path.display(),
                    "decode counts file is damaged; the day counts from this start"
                ),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => warn!(
                ?err,
                path = %path.display(),
                "decode counts file cannot be read; the day counts from this start"
            ),
        }
        Self {
            path,
            tally,
            saved: Mutex::default(),
        }
    }

    /// Writes the current day's sums when they changed since the last save.
    /// Returns whether a line was written. Nothing is written before this
    /// process counts its first message, so the file it read stays as it was.
    /// A failure is logged once per run of failures and tried again next time.
    pub fn save(&self) -> bool {
        let mut saved = self.saved.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(day) = self.tally.live_day() else {
            return false;
        };
        let counts = self.tally.counts_on(day);
        if !worth_saving(saved.last, day, &counts) {
            return false;
        }
        match write_line(&self.path, &to_line(day, &counts)) {
            Ok(()) => {
                *saved = Saved {
                    last: Some((day, counts)),
                    failing: false,
                };
                true
            }
            Err(err) => {
                if !std::mem::replace(&mut saved.failing, true) {
                    error!(
                        code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                        stage = "decode_day_save",
                        ?err,
                        path = %self.path.display(),
                        "the day's decode counts were not saved; a restart now would lose them \
                         (logged once until a save works)"
                    );
                }
                false
            }
        }
    }
}

fn write_line(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let tmp = path.with_extension("tmp");
    crate::wal_applied_watermark::write_fresh(&tmp, line.as_bytes())?;
    std::fs::rename(&tmp, path)
}

/// The production file, once [`start_decode_day_file`] opened it.
static FILE: OnceLock<DecodeDayFile<'static>> = OnceLock::new();

fn save_forever(file: &DecodeDayFile<'static>) {
    loop {
        std::thread::sleep(Duration::from_secs(SAVE_EVERY_SECS));
        let _written = file.save();
    }
}

/// Reads `path` back into the process-wide tally and saves the tally there
/// about once a minute on its own thread. Only the first call does anything.
pub fn start_decode_day_file(path: PathBuf) {
    let mut first = false;
    let file = FILE.get_or_init(|| {
        first = true;
        off_worker(|| DecodeDayFile::open(path, decode_day_tally()))
    });
    if !first {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("tv-decode-day".to_string())
        .spawn(move || save_forever(file));
    if let Err(err) = spawned {
        error!(
            code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
            stage = "decode_day_thread",
            ?err,
            "the decode counts thread did not start; the counts are saved only when the drain ends"
        );
    }
}

/// Saves the process-wide tally now. Does nothing, and returns `false`, before
/// [`start_decode_day_file`].
pub fn save_decode_day_now() -> bool {
    FILE.get().is_some_and(|file| off_worker(|| file.save()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 20_800;
    const DAY_NANOS: i64 = 86_400 * 1_000_000_000;

    fn counts(first: u64) -> DecodeCounts {
        DecodeCounts::from_values(std::array::from_fn(|i| first + i as u64))
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tv-decode-day-{tag}-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&dir);
        dir.join("state").join("decode-day.counts")
    }

    #[test]
    fn test_to_line_and_parse_round_trip_and_refuse_every_change() {
        let line = to_line(DAY, &counts(7));
        assert_eq!(parse(&line), Some((DAY, counts(7))));
        assert!(line.starts_with("v1 20800 7 8 9 10 11 12 13 14 15 16 "));
        for at in 0..line.len() {
            let mut bytes = line.clone().into_bytes();
            bytes[at] = if bytes[at] == b'1' { b'2' } else { b'1' };
            let changed = String::from_utf8(bytes).unwrap_or_default();
            assert_eq!(parse(&changed), None, "byte {at} of {line:?}");
            assert_eq!(parse(&line[..at]), None, "cut at {at}");
        }
        assert_eq!(parse(&format!("{line}1")), None);
    }

    #[test]
    fn test_worth_saving_never_writes_a_day_back_down() {
        let last = Some((DAY, counts(100)));
        assert!(worth_saving(None, DAY, &counts(1)), "the first save");
        assert!(!worth_saving(last, DAY, &counts(100)), "nothing new");
        assert!(worth_saving(last, DAY, &counts(101)));
        assert!(worth_saving(last, DAY + 1, &counts(1)), "a new day");
        for at in 0..DECODE_COUNT_FIELDS {
            let mut half_cleared = counts(101).values();
            half_cleared[at] = 0;
            let half_cleared = DecodeCounts::from_values(half_cleared);
            assert!(!worth_saving(last, DAY, &half_cleared), "number {at}");
        }
    }

    /// Regression (2026-12-24): the counts lived in memory only, so a restart
    /// in the session lost the earlier part of the day. Three processes of one
    /// day must read as one.
    #[test]
    fn test_regression_a_restart_keeps_the_whole_day() {
        let path = scratch("restart");
        for (run, first) in [10_u64, 200, 3_000].into_iter().enumerate() {
            let tally = DecodeDayTally::new();
            let file = DecodeDayFile::open(path.clone(), &tally);
            assert!(!file.save(), "run {run}: nothing new to save yet");
            tally.note_message(DAY * DAY_NANOS + 1, &counts(first));
            assert!(file.save());
            assert!(!file.save(), "run {run}: an unchanged day is not rewritten");
        }
        let after = DecodeDayTally::new();
        let _file = DecodeDayFile::open(path, &after);
        assert_eq!(
            after.counts_on(DAY),
            counts(10).plus(&counts(200)).plus(&counts(3_000))
        );
        assert_eq!(after.counts_on(DAY + 1), DecodeCounts::default());
    }

    #[test]
    fn test_open_starts_at_zero_on_a_damaged_file_and_save_replaces_it() {
        let path = scratch("damaged");
        std::fs::create_dir_all(path.parent().expect("folder")).expect("folder");
        std::fs::write(&path, "v1 20800 1 2 3").expect("damaged file");
        let tally = DecodeDayTally::new();
        let file = DecodeDayFile::open(path.clone(), &tally);
        assert_eq!(tally.counts_on(DAY), DecodeCounts::default());
        tally.note_message(DAY * DAY_NANOS + 1, &counts(1));
        assert!(file.save());
        let text = std::fs::read_to_string(&path).expect("saved line");
        assert_eq!(parse(&text), Some((DAY, counts(1))));
    }

    /// A save that fails (the folder's name is taken by a file) reports `false`
    /// and works again once the cause is gone.
    #[test]
    fn test_save_recovers_after_a_failed_write() {
        let path = scratch("blocked");
        let folder = path.parent().expect("folder").to_path_buf();
        std::fs::create_dir_all(folder.parent().expect("root")).expect("root");
        std::fs::write(&folder, "in the way").expect("blocker");
        let tally = DecodeDayTally::new();
        let file = DecodeDayFile::open(path, &tally);
        tally.note_message(DAY * DAY_NANOS + 1, &counts(1));
        assert!(!file.save());
        std::fs::remove_file(&folder).expect("unblock");
        assert!(file.save(), "the same counts are tried again");
    }

    /// The production pair, on a scratch path: nothing is written before the
    /// start, and the end-of-drain save reaches the file.
    #[test]
    fn test_start_decode_day_file_arms_save_decode_day_now() {
        assert!(!save_decode_day_now(), "not started: nothing to write to");
        let path = scratch("start");
        start_decode_day_file(path.clone());
        start_decode_day_file(scratch("ignored"));
        decode_day_tally().note_message(DAY * DAY_NANOS + 1, &counts(1));
        assert!(save_decode_day_now());
        let text = std::fs::read_to_string(&path).expect("saved line");
        assert_eq!(parse(&text), Some((DAY, counts(1))));
    }
}
