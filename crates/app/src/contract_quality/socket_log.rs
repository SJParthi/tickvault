//! Which instrument sat on which main-feed socket, and when. One append-only
//! text file per IST day, so a restart adds to the day instead of losing it.
//!
//! `data/state/contract-sockets/<YYYY-MM-DD>.log`, one line per change:
//!
//! ```text
//! P <secs>                          a process began writing
//! G <secs>                          the same process begins again: after a
//!                                   failed write, or on a new day
//! L <secs>                          it was still running, once a minute
//! A <secs> <slot|-> <segment> <id>  on a socket from <secs>
//! R <secs> <segment> <id>           on no socket from <secs>
//! B <secs> <slot|-> <segment> <id>  a backup copy from <secs>
//! C <secs> <segment> <id>           no backup copy from <secs>
//! D <secs> <slot>                   the socket was seen down
//! U <secs> <slot>                   the last time it was seen down
//! ```
//!
//! `<secs>` is the IST second of the day, `<segment>` the wire segment byte.
//! A `P` or `G` line ends everything held before it. `D` and `U` are both
//! times the socket was seen down, so they never claim more than was seen; the
//! feed-gap table has the exact times, but writes a gap only once it ends.
//!
//! The `L` lines are what shows an app that died and never came back that day:
//! nothing else is written then, no index prints a candle either, and without
//! them the rest of the day would read as a market that closed early.
//!
//! Cold: written by the job's own task when something changed, read once by the
//! evening job. A line that cannot be read is counted, and a day with one is
//! never marked complete.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use chrono::NaiveDate;

use super::ContractKey;
use super::grade::{ContractStays, SocketStay};
use super::spans::Span;

/// Folder of the day files.
pub const SOCKET_LOG_DIR: &str = "data/state/contract-sockets";

/// Days a file is kept.
pub const SOCKET_LOG_KEEP_DAYS: i64 = 10;

/// Largest file read (a full day is about 1 MiB per process start).
const READ_CAP_BYTES: u64 = 64 * 1024 * 1024;

const DAY_SECS: u32 = 86_400;

/// Seconds between two `L` lines.
pub const ALIVE_EVERY_SECS: u32 = 60;

/// A process that wrote nothing for longer than this had stopped. Longer than
/// [`ALIVE_EVERY_SECS`], so its last minute is never claimed.
const ALIVE_SLACK_SECS: u32 = 90;

/// One instrument on the main feed now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Assignment {
    /// The instrument.
    pub key: ContractKey,
    /// Its socket's pool-wide number, `None` when it is not known.
    pub slot: Option<u8>,
    /// IST second of the day it was put there.
    pub from: u32,
}

/// The backup copies now: the instruments, and the one socket that carries them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackupNow {
    /// The instruments, sorted.
    pub keys: BTreeSet<ContractKey>,
    /// The socket carrying them, `None` when it is not known.
    pub slot: Option<u8>,
}

/// Everything one poll saw.
#[derive(Clone, Copy, Debug)]
pub struct SeenNow<'a> {
    /// IST second of the day.
    pub secs: u32,
    /// The poll before, for a socket that came back since.
    pub previous_secs: u32,
    /// Every instrument on the main feed.
    pub contracts: &'a [Assignment],
    /// The backup copies.
    pub backup: &'a BackupNow,
    /// Sockets that carry an instrument and are down.
    pub down: &'a BTreeSet<u8>,
}

/// The `P` line. Pure.
#[must_use]
pub fn process_line(secs: u32) -> String {
    format!("P {secs}\n")
}

/// The `G` line. Pure.
#[must_use]
pub fn again_line(secs: u32) -> String {
    format!("G {secs}\n")
}

/// The `L` line. Pure.
#[must_use]
pub fn alive_line(secs: u32) -> String {
    format!("L {secs}\n")
}

fn slot_text(slot: Option<u8>) -> String {
    slot.map_or_else(|| "-".to_owned(), |s| s.to_string())
}

/// What this process last wrote for the day.
#[derive(Debug, Default)]
pub struct WrittenState {
    primary: HashMap<ContractKey, Option<u8>>,
    backup: BackupNow,
    down: BTreeSet<u8>,
}

impl WrittenState {
    /// The lines that turn what was written into `seen`, and remembers it as
    /// written. Empty when nothing changed. O(instruments), cold.
    pub fn lines_for(&mut self, seen: SeenNow<'_>) -> String {
        let SeenNow {
            secs,
            previous_secs,
            contracts,
            backup,
            down,
        } = seen;
        let mut out = String::new();
        for slot in down.difference(&self.down) {
            out += &format!("D {secs} {slot}\n");
        }
        for slot in self.down.difference(down) {
            out += &format!("U {previous_secs} {slot}\n");
        }
        self.down = down.clone();
        let mut held: BTreeSet<ContractKey> = BTreeSet::new();
        for a in contracts {
            held.insert(a.key);
            if self.primary.get(&a.key) != Some(&a.slot) {
                out += &format!(
                    "A {} {} {} {}\n",
                    a.from,
                    slot_text(a.slot),
                    a.key.1,
                    a.key.0
                );
                self.primary.insert(a.key, a.slot);
            }
        }
        let gone: BTreeSet<ContractKey> = self
            .primary
            .keys()
            .filter(|k| !held.contains(*k))
            .copied()
            .collect();
        for key in &gone {
            out += &format!("R {secs} {} {}\n", key.1, key.0);
            self.primary.remove(key);
        }
        let moved = self.backup.slot != backup.slot;
        for key in &self.backup.keys {
            if !backup.keys.contains(key) {
                out += &format!("C {secs} {} {}\n", key.1, key.0);
            }
        }
        for key in &backup.keys {
            if moved || !self.backup.keys.contains(key) {
                out += &format!("B {secs} {} {} {}\n", slot_text(backup.slot), key.1, key.0);
            }
        }
        self.backup = backup.clone();
        out
    }
}

/// One day read back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SocketDay {
    /// Where each instrument sat.
    pub contracts: HashMap<ContractKey, ContractStays>,
    /// When a socket was seen down.
    pub downs: Vec<(u8, Span)>,
    /// When no process was keeping this record: before the day's first one,
    /// between two, and after the last.
    pub app_silent: Vec<Span>,
    /// Lines that could not be read.
    pub malformed: u32,
}

struct Line {
    kind: u8,
    secs: u32,
    slot: Option<u8>,
    key: ContractKey,
}

fn parse_line(line: &str) -> Option<Line> {
    let mut parts = line.split(' ');
    let kind = parts.next()?;
    let secs: u32 = parts.next()?.parse().ok()?;
    if secs > DAY_SECS {
        return None;
    }
    let mut slot = None;
    let kind = match kind {
        "P" | "G" | "L" | "A" | "R" | "B" | "C" | "D" | "U" => kind.as_bytes().first().copied()?,
        _ => return None,
    };
    if matches!(kind, b'A' | b'B') {
        slot = match parts.next()? {
            "-" => None,
            number => Some(number.parse().ok()?),
        };
    } else if matches!(kind, b'D' | b'U') {
        slot = Some(parts.next()?.parse().ok()?);
    }
    let key = if matches!(kind, b'P' | b'G' | b'L' | b'D' | b'U') {
        (0, 0)
    } else {
        let segment: u8 = parts.next()?.parse().ok()?;
        (parts.next()?.parse().ok()?, segment)
    };
    parts.next().is_none().then_some(Line {
        kind,
        secs,
        slot,
        key,
    })
}

/// Ends the open stay at `secs`.
fn close(stays: &mut [SocketStay], secs: u32) {
    if let Some(last) = stays.last_mut()
        && last.span.1 == u32::MAX
    {
        last.span.1 = secs.max(last.span.0);
    }
}

/// Starts a stay. The same socket again (a line written twice after a failed
/// write) keeps the open stay and its earlier start.
fn begin(stays: &mut Vec<SocketStay>, secs: u32, slot: Option<u8>) {
    if let Some(last) = stays.last_mut()
        && last.span.1 == u32::MAX
        && last.slot == slot
    {
        last.span.0 = last.span.0.min(secs);
        return;
    }
    close(stays, secs);
    stays.push(SocketStay {
        span: (secs, u32::MAX),
        slot,
    });
}

/// Reads a day file's text. Pure, O(lines), with one pass over every
/// instrument per process start.
#[must_use]
pub fn parse_socket_log(text: &str) -> SocketDay {
    let mut day = SocketDay::default();
    let mut down: BTreeMap<u8, u32> = BTreeMap::new();
    // The newest second the current process is known to have been running.
    let mut alive: Option<u32> = None;
    for raw in text.lines().filter(|l| !l.is_empty()) {
        let Some(line) = parse_line(raw) else {
            day.malformed = day.malformed.saturating_add(1);
            continue;
        };
        if line.kind == b'P' {
            let stopped = alive.map_or(0, |at| at.saturating_add(ALIVE_SLACK_SECS));
            if stopped < line.secs {
                day.app_silent.push((stopped, line.secs));
            }
        }
        alive = Some(alive.map_or(line.secs, |at| at.max(line.secs)));
        if line.kind == b'L' {
            continue;
        }
        if matches!(line.kind, b'P' | b'G') {
            for stays in day.contracts.values_mut() {
                close(&mut stays.primary, line.secs);
                close(&mut stays.backup, line.secs);
            }
            let open = std::mem::take(&mut down);
            day.downs.extend(
                open.into_iter()
                    .map(|(slot, from)| (slot, (from, line.secs))),
            );
            continue;
        }
        if let (b'D' | b'U', Some(slot)) = (line.kind, line.slot) {
            if line.kind == b'D' {
                down.entry(slot).or_insert(line.secs);
            } else if let Some(from) = down.remove(&slot) {
                day.downs.push((slot, (from, line.secs)));
            }
            continue;
        }
        let stays = day.contracts.entry(line.key).or_default();
        match line.kind {
            b'A' => begin(&mut stays.primary, line.secs, line.slot),
            b'B' => begin(&mut stays.backup, line.secs, line.slot),
            b'R' => close(&mut stays.primary, line.secs),
            _ => close(&mut stays.backup, line.secs),
        }
    }
    for stays in day.contracts.values_mut() {
        close(&mut stays.primary, DAY_SECS);
        close(&mut stays.backup, DAY_SECS);
    }
    day.downs.extend(
        down.into_iter()
            .map(|(slot, from)| (slot, (from, DAY_SECS))),
    );
    if let Some(stopped) = alive.map(|at| at.saturating_add(ALIVE_SLACK_SECS))
        && stopped < DAY_SECS
    {
        day.app_silent.push((stopped, DAY_SECS));
    }
    day
}

/// The day's file.
#[must_use]
pub fn socket_log_path(dir: &Path, day: NaiveDate) -> PathBuf {
    dir.join(format!("{}.log", day.format("%Y-%m-%d")))
}

/// Appends `text` to the day's file and syncs it.
///
/// # Errors
/// The folder, the write or the sync failed; the caller writes everything
/// again next time.
pub fn append_socket_log(dir: &Path, day: NaiveDate, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(socket_log_path(dir, day))?;
    file.write_all(text.as_bytes())?;
    file.sync_data()
}

/// Reads the day's file back; `Ok(None)` when there is none.
///
/// # Errors
/// It exists and could not be read, or is larger than any real day.
pub fn read_socket_log(dir: &Path, day: NaiveDate) -> std::io::Result<Option<SocketDay>> {
    let file = match std::fs::File::open(socket_log_path(dir, day)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut text = String::new();
    file.take(READ_CAP_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > READ_CAP_BYTES {
        return Err(std::io::Error::other("the socket record is too large"));
    }
    Ok(Some(parse_socket_log(&text)))
}

/// Removes day files older than [`SOCKET_LOG_KEEP_DAYS`]. Best effort.
pub fn sweep_socket_logs(dir: &Path, today: NaiveDate) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .file_name()
            .to_str()
            .and_then(|n| n.strip_suffix(".log"))
            .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
            .is_some_and(|d| today.signed_duration_since(d).num_days() > SOCKET_LOG_KEEP_DAYS);
        if old {
            let _removed = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const A: ContractKey = (27, 0);
    const B: ContractKey = (27, 2);

    fn on(key: ContractKey, slot: u8, from: u32) -> Assignment {
        Assignment {
            key,
            slot: Some(slot),
            from,
        }
    }

    fn backup(keys: &[ContractKey], slot: Option<u8>) -> BackupNow {
        BackupNow {
            keys: keys.iter().copied().collect(),
            slot,
        }
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tv_socket_log_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn seen<'a>(
        secs: u32,
        contracts: &'a [Assignment],
        backup: &'a BackupNow,
        down: &'a BTreeSet<u8>,
    ) -> SeenNow<'a> {
        SeenNow {
            secs,
            previous_secs: secs - 5,
            contracts,
            backup,
            down,
        }
    }

    #[test]
    fn test_lines_for_writes_only_changes_and_parse_socket_log_reads_them_back() {
        let none = BTreeSet::new();
        let both = [on(A, 0, 31_002), on(B, 3, 31_005)];
        let copy = backup(&[B], Some(0));
        let mut state = WrittenState::default();
        let mut text = process_line(31_000);
        text += &state.lines_for(seen(31_010, &both, &copy, &none));
        assert_eq!(
            state.lines_for(seen(31_020, &both, &copy, &none)),
            "",
            "nothing changed, nothing written"
        );
        // B moves socket, A leaves, the backup ends.
        let moved = [on(B, 4, 39_995)];
        text += &state.lines_for(seen(40_000, &moved, &backup(&[], Some(0)), &none));
        let day = parse_socket_log(&text);
        assert_eq!((day.malformed, day.downs.len()), (0, 0));
        assert_eq!(day.contracts[&A].primary[0].span, (31_002, 40_000));
        let b = &day.contracts[&B];
        assert_eq!(b.primary[0].span, (31_005, 39_995));
        let second = SocketStay {
            span: (39_995, 86_400),
            slot: Some(4),
        };
        assert_eq!(b.primary[1], second);
        let copy_stay = SocketStay {
            span: (31_010, 40_000),
            slot: Some(0),
        };
        assert_eq!(b.backup, [copy_stay]);
    }

    #[test]
    fn test_lines_for_a_down_socket_is_only_claimed_while_it_was_seen_down() {
        let mut state = WrittenState::default();
        let none = BTreeSet::new();
        let three = BTreeSet::from([3]);
        let copy = BackupNow::default();
        let mut text = state.lines_for(seen(36_000, &[], &copy, &three));
        text += &state.lines_for(seen(36_005, &[], &copy, &three));
        text += &state.lines_for(seen(36_065, &[], &copy, &none));
        text += &state.lines_for(seen(50_000, &[], &copy, &three));
        assert_eq!(text, "D 36000 3\nU 36060 3\nD 50000 3\n");
        // The one that never came back runs to the end of the day, or to the
        // next process.
        assert_eq!(
            parse_socket_log(&text).downs,
            [(3, (36_000, 36_060)), (3, (50_000, 86_400))]
        );
        text += &process_line(51_000);
        assert_eq!(parse_socket_log(&text).downs[1], (3, (50_000, 51_000)));
    }

    #[test]
    fn test_process_line_ends_what_the_earlier_process_held() {
        let text = "P 31000\nA 31001 3 2 27\nP 36120\nA 36180 1 2 27\n";
        let day = parse_socket_log(text);
        let spans: Vec<_> = day.contracts[&B].primary.iter().map(|s| s.span).collect();
        assert_eq!(spans, [(31_001, 36_120), (36_180, 86_400)]);
    }

    #[test]
    fn test_alive_line_and_again_line_show_when_no_process_was_running() {
        let mut text = process_line(31_000);
        text += "A 31001 3 2 27\n";
        text += &alive_line(50_400);
        // Died just after 14:00 and never came back.
        assert_eq!(
            parse_socket_log(&text).app_silent,
            [(0, 31_000), (50_490, 86_400)]
        );
        // The same process again is not a stop; a new process is.
        text += &again_line(52_000);
        text += &process_line(53_000);
        text += &alive_line(86_390);
        let day = parse_socket_log(&text);
        assert_eq!(day.app_silent, [(0, 31_000), (52_090, 53_000)]);
        assert_eq!(day.contracts[&B].primary[0].span, (31_001, 52_000));
        assert_eq!(day.malformed, 0);
        // A quick restart claims nothing: the last minute is not known.
        let quick = parse_socket_log("G 5\nL 100\nP 190\nL 86390\n");
        assert!(quick.app_silent.is_empty());
    }

    #[test]
    fn test_parse_socket_log_counts_every_line_it_cannot_read() {
        for bad in [
            "A",
            "A x 1 2 27",
            "A 5 1 2",
            "A 5 1 2 27 9",
            "A 86401 1 2 27",
            "A 5 300 2 27",
            "Z 5 2 27",
            "A 5 1 2 -1",
            "R 5 2",
            "P",
            "L 5 1",
            "D 5",
            "U 5 x",
        ] {
            assert_eq!(parse_socket_log(bad).malformed, 1, "{bad}");
        }
        // A torn last line does not take the rest with it.
        let day = parse_socket_log("P 1\nA 2 - 2 27\nA 3 1 2 2");
        assert_eq!(day.contracts[&B].primary[0].slot, None);
    }

    #[test]
    fn test_append_socket_log_then_read_socket_log_then_sweep_socket_logs_at_socket_log_path() {
        let d = dir("files");
        let day = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
        assert_eq!(read_socket_log(&d, day).expect("no file is fine"), None);
        append_socket_log(&d, day, "P 1\n").expect("append");
        append_socket_log(&d, day, "A 2 1 2 27\n").expect("append");
        let read = read_socket_log(&d, day).expect("read").expect("a file");
        assert_eq!(read.contracts.len(), 1);
        let old = day - chrono::Days::new(11);
        append_socket_log(&d, old, "P 1\n").expect("append");
        std::fs::write(d.join("notes.txt"), "x").expect("write");
        sweep_socket_logs(&d, day);
        assert!(!socket_log_path(&d, old).exists());
        assert!(socket_log_path(&d, day).exists() && d.join("notes.txt").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    proptest! {
        /// No text makes the reader fail, and every stay it returns runs
        /// forwards inside the day.
        #[test]
        fn proptest_parse_socket_log_never_panics_and_stays_run_forward(
            lines in proptest::collection::vec(
                (0_usize..9, 0_u32..90_000, 0_u8..5, 0_u64..3), 0..60),
        ) {
            let text: String = lines
                .iter()
                .map(|(kind, secs, slot, id)| match kind {
                    0 => format!("P {secs}\n"),
                    1 => format!("A {secs} {slot} 2 {id}\n"),
                    2 => format!("R {secs} 2 {id}\n"),
                    3 => format!("B {secs} - 2 {id}\n"),
                    4 => format!("C {secs} 2 {id}\n"),
                    5 => format!("D {secs} {slot}\n"),
                    6 => format!("L {secs}\n"),
                    7 => format!("G {secs}\n"),
                    _ => format!("U {secs} {slot}\n"),
                })
                .collect();
            let day = parse_socket_log(&text);
            for stays in day.contracts.values() {
                for s in stays.primary.iter().chain(&stays.backup) {
                    prop_assert!(s.span.0 <= s.span.1 && s.span.1 <= 86_400);
                }
            }
            prop_assert!(day.app_silent.iter().all(|s| s.0 < s.1 && s.1 <= 86_400));
        }
    }
}
