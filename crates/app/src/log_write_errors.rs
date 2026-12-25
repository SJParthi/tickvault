//! Counts the log lines a sink's file refused (2026-12-24 audit).
//!
//! A log sink hands its lines to a `tracing-appender` thread. That thread
//! counts a line only when its queue is full; a line whose write FAILS (a
//! full disk answers at once, so the queue never fills) is thrown away with
//! no count. `tv_log_lines_dropped_total` then stayed at 0, and its alarm
//! quiet, while every line was being lost. [`CountedWriter`] wraps the file
//! and counts those lines; `publish_log_drop_counters` adds the count to the
//! sink's dropped lines, so the existing metric and alarm cover both.
//!
//! It also repairs the line after a cut one: when a write stopped part way,
//! the next line starts with a newline, so it is not glued to the cut one
//! and still parses as JSON. A crash or a full disk can leave such a cut line
//! for the NEXT process, so a sink that opens its file again looks at how it
//! ends first ([`CountedWriter::after`]).
//!
//! Runs on the sink's own thread, never on the thread that logged. One
//! branch per line on top of the write, no allocation.

use std::io::{Error, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// One failed-line count per wrapped sink. Boot-time registration only.
static FAILED_BY_SINK: Mutex<Vec<(&'static str, Arc<AtomicU64>)>> = Mutex::new(Vec::new());

/// Lines the file of `sink` refused since the process started. O(sinks), at
/// most about ten, read on the slow drop-count timer.
#[must_use]
pub fn failed_log_lines(sink: &str) -> u64 {
    FAILED_BY_SINK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(name, _)| *name == sink)
        .fold(0_u64, |sum, (_, failed)| {
            sum.saturating_add(failed.load(Ordering::Relaxed))
        })
}

/// Whether the file at `path` ends part way through a line: it has bytes and
/// the last one is not a newline. A missing or unreadable file reads `false`.
/// One open and a one-byte read.
#[must_use]
pub fn ends_mid_line(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut last = [0_u8; 1];
    file.seek(SeekFrom::End(-1)).is_ok() && file.read_exact(&mut last).is_ok() && last != *b"\n"
}

/// A sink's file, with its failed lines counted under the sink's name.
pub struct CountedWriter<W> {
    inner: W,
    failed: Arc<AtomicU64>,
    /// The last line stopped part way, so the file does not end in a newline.
    cut_line: bool,
}

impl<W: Write> CountedWriter<W> {
    /// Wraps `inner` and registers its count under `sink`, the same name the
    /// sink registers its dropped-line counter under.
    pub fn new(sink: &'static str, inner: W) -> Self {
        let failed = Arc::new(AtomicU64::new(0));
        FAILED_BY_SINK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((sink, Arc::clone(&failed)));
        Self {
            inner,
            failed,
            cut_line: false,
        }
    }

    /// Starts the first line on a line of its own when `file`, the one this
    /// sink appends to, was left with a cut line by an earlier process.
    #[must_use]
    pub fn after(mut self, file: &Path) -> Self {
        self.cut_line = ends_mid_line(file);
        self
    }

    fn write_line(&mut self, line: &[u8]) -> std::io::Result<()> {
        if self.cut_line {
            self.inner.write_all(b"\n")?;
            self.cut_line = false;
        }
        let mut rest = line;
        while !rest.is_empty() {
            let result = match self.inner.write(rest) {
                Ok(0) => Err(Error::from(ErrorKind::WriteZero)),
                Err(err) if err.kind() == ErrorKind::Interrupted => Ok(0),
                other => other,
            };
            match result {
                Ok(written) => rest = rest.get(written..).unwrap_or_default(),
                Err(err) => {
                    self.cut_line = rest.len() < line.len();
                    return Err(err);
                }
            }
        }
        Ok(())
    }
}

impl<W: Write> Write for CountedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.write_all(buf).map(|()| buf.len())
    }

    /// The appender thread calls this once per log line.
    fn write_all(&mut self, line: &[u8]) -> std::io::Result<()> {
        let result = self.write_line(line);
        if result.is_err() {
            self.failed.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk with `room` bytes left: takes what fits, then says it is full.
    struct SmallDisk {
        room: usize,
        file: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for SmallDisk {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.room == 0 {
                return Err(Error::other("no space left on device"));
            }
            let fits = buf.len().min(self.room);
            self.room -= fits;
            self.file.lock().unwrap().extend_from_slice(&buf[..fits]);
            Ok(fits)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn text(file: &Arc<Mutex<Vec<u8>>>) -> String {
        String::from_utf8(file.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn test_regression_failed_log_lines_counts_lines_a_full_disk_refused() {
        let file = Arc::new(Mutex::new(Vec::new()));
        let mut writer = CountedWriter::new(
            "test_full_disk",
            SmallDisk {
                room: 10,
                file: Arc::clone(&file),
            },
        );
        assert!(writer.write_all(b"{\"a\":1}\n").is_ok());
        assert_eq!(failed_log_lines("test_full_disk"), 0);
        assert!(
            writer.write_all(b"{\"b\":2}\n").is_err(),
            "cut after 2 bytes"
        );
        assert!(writer.write_all(b"{\"c\":3}\n").is_err(), "nothing fits");
        assert_eq!(failed_log_lines("test_full_disk"), 2);
        assert_eq!(failed_log_lines("another_sink"), 0);

        // Space comes back: the next line stands on its own.
        writer.inner.room = 100;
        assert!(writer.write_all(b"{\"d\":4}\n").is_ok());
        assert_eq!(text(&file), "{\"a\":1}\n{\"\n{\"d\":4}\n");
        assert_eq!(failed_log_lines("test_full_disk"), 2);
    }

    #[test]
    fn test_ends_mid_line_reads_only_a_cut_file_as_cut() {
        let path = std::env::temp_dir().join(format!("tv-mid-line-{}", std::process::id()));
        for (body, cut) in [("", false), ("{}\n", false), ("{\"a", true), ("a\nb", true)] {
            std::fs::write(&path, body).unwrap();
            assert_eq!(ends_mid_line(&path), cut, "{body:?}");
            let writer = CountedWriter::new("test_after", Vec::<u8>::new()).after(&path);
            assert_eq!(writer.cut_line, cut, "{body:?}");
        }
        std::fs::remove_file(&path).unwrap();
        assert!(!ends_mid_line(&path), "no file");
    }

    #[test]
    fn test_a_line_refused_whole_adds_no_blank_line() {
        let file = Arc::new(Mutex::new(Vec::new()));
        let mut writer = CountedWriter::new(
            "test_refused_whole",
            SmallDisk {
                room: 0,
                file: Arc::clone(&file),
            },
        );
        assert!(writer.write_all(b"one\n").is_err());
        writer.inner.room = 100;
        assert!(writer.write_all(b"two\n").is_ok());
        assert_eq!(text(&file), "two\n");
    }

    #[test]
    fn test_counted_writer_on_a_real_log_thread_counts_what_the_library_does_not() {
        let disk = SmallDisk {
            room: 0,
            file: Arc::new(Mutex::new(Vec::new())),
        };
        let (mut sink, guard) =
            tracing_appender::non_blocking(CountedWriter::new("test_log_thread", disk));
        let library_count = sink.error_counter();
        for _ in 0..5 {
            assert!(
                sink.write_all(b"a line\n").is_ok(),
                "the caller sees no error"
            );
        }
        drop(guard); // the thread finishes its queue
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while failed_log_lines("test_log_thread") < 5 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(failed_log_lines("test_log_thread"), 5);
        assert_eq!(
            library_count.dropped_lines(),
            0,
            "why the wrapper is needed"
        );
    }
}
