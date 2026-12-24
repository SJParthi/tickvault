//! The diary's own file, and sending rows to the database.
//!
//! `data/state/trade-diary.json` holds the day so far: open trades, day
//! totals and rows the database has not accepted yet. It is written whole to
//! a temporary file, synced, and renamed over the old one, so a crash leaves
//! either the old day or the new one, never half of each. A file that cannot
//! be read is set aside as `trade-diary.json.bad` and the day starts empty
//! with `records_lost` on its rows.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use anyhow::Result;
use tickvault_storage::strategy_diary_persistence::StrategyDiaryWriter;

use super::journal::{DIARY_FILE_VERSION, DiaryFile};

/// The diary file, under the app's working folder like every other state file.
pub const DIARY_FILE_PATH: &str = "data/state/trade-diary.json";
/// Rows sent in one request.
pub const ROWS_PER_SEND: usize = 500;
/// Failed single-row sends in a row before the database is taken as away.
const SINGLE_ROW_FAILURES: usize = 2;

/// What was found on disk.
#[derive(Debug)]
pub enum LoadedFile {
    /// No file: a first start.
    Missing,
    Found(Box<DiaryFile>),
    /// Unreadable; set aside. Carries why.
    Damaged(String),
}

/// Reads the diary file. Blocking, cold, once per start.
#[must_use]
pub fn load_diary_file(path: &Path) -> LoadedFile {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return LoadedFile::Missing,
        Err(e) => return set_aside(path, format!("read: {e}")),
    };
    let why = match serde_json::from_slice::<DiaryFile>(&bytes) {
        Ok(f) if f.version == DIARY_FILE_VERSION => return LoadedFile::Found(Box::new(f)),
        Ok(f) => format!("version {} is not {DIARY_FILE_VERSION}", f.version),
        Err(e) => format!("contents: {e}"),
    };
    set_aside(path, why)
}

/// Keeps a file that could not be used, so the next save does not write over
/// it.
fn set_aside(path: &Path, why: String) -> LoadedFile {
    let aside = path.with_extension("json.bad");
    match fs::rename(path, &aside) {
        Ok(()) => LoadedFile::Damaged(why),
        Err(e) => LoadedFile::Damaged(format!("{why}; could not be set aside: {e}")),
    }
}

/// Writes the diary file: temporary file, sync, rename, folder sync.
/// Blocking, cold, O(rows and open trades).
///
/// # Errors
/// Any step failed; the previous file is still in place.
pub fn save_diary_file(path: &Path, file: &DiaryFile) -> Result<()> {
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(folder) = folder {
        fs::create_dir_all(folder)?;
    }
    let bytes = serde_json::to_vec(file)?;
    let temp = path.with_extension("json.tmp");
    let mut out = fs::File::create(&temp)?;
    out.write_all(&bytes)?;
    out.sync_all()?;
    drop(out);
    fs::rename(&temp, path)?;
    if let Some(folder) = folder {
        fs::File::open(folder)?.sync_all()?;
    }
    Ok(())
}

/// What one [`send_rows`] pass did.
#[derive(Debug, Default)]
pub struct Sent<R> {
    pub landed: usize,
    /// Rows the database refused twice while it accepted others. Taken out of
    /// the queue: they can never be saved.
    pub refused: Vec<R>,
    /// The last failure, when any row was left for later.
    pub failure: Option<String>,
}

/// Sends up to [`ROWS_PER_SEND`] rows from the front of `rows` and takes out
/// what landed. One bad row makes the database refuse its whole request, so
/// after a refusal the rows go one at a time; a row is given up only when it
/// fails twice and another row lands between, which rules out a database that
/// is simply away. Blocking (each request is bounded by the writer's timeout),
/// cold, O([`ROWS_PER_SEND`]).
pub fn send_rows<R>(
    writer: &mut StrategyDiaryWriter,
    rows: &mut VecDeque<R>,
    mut append: impl FnMut(&mut StrategyDiaryWriter, &R) -> Result<()>,
) -> Sent<R> {
    let n = rows.len().min(ROWS_PER_SEND);
    let mut out = Sent {
        landed: 0,
        refused: Vec::new(),
        failure: None,
    };
    if n == 0 {
        return out;
    }
    writer.discard_pending();
    let mut whole: Result<()> = Ok(());
    for r in rows.iter().take(n) {
        whole = append(writer, r);
        if whole.is_err() {
            break;
        }
    }
    if whole.and_then(|()| writer.flush()).is_ok() {
        rows.drain(..n);
        out.landed = n;
        return out;
    }
    let mut send_one = |writer: &mut StrategyDiaryWriter, r: &R| -> Result<()> {
        writer.discard_pending();
        append(writer, r)?;
        writer.flush()
    };
    let mut held: Vec<R> = Vec::new();
    for _ in 0..n {
        let Some(r) = rows.pop_front() else {
            break;
        };
        match send_one(writer, &r) {
            Ok(()) => {
                out.landed += 1;
                for again in held.drain(..) {
                    match send_one(writer, &again) {
                        Ok(()) => out.landed += 1,
                        Err(e) => {
                            out.failure = Some(format!("{e:#}"));
                            out.refused.push(again);
                        }
                    }
                }
            }
            Err(e) => {
                out.failure = Some(format!("{e:#}"));
                held.push(r);
                if held.len() >= SINGLE_ROW_FAILURES {
                    break;
                }
            }
        }
    }
    // To the back: a bad row must not stand in front of good ones.
    rows.extend(held);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trade_diary::journal::Journal;
    use std::path::PathBuf;

    fn temp_path(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tv-trade-diary-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("state").join("trade-diary.json")
    }

    #[test]
    fn test_save_diary_file_then_load_diary_file_round_trips() {
        let path = temp_path("round");
        assert!(matches!(load_diary_file(&path), LoadedFile::Missing));
        let mut journal = Journal::new(20_800);
        journal.on_app_start();
        let file = journal.to_file();
        save_diary_file(&path, &file).expect("first save makes the folder");
        save_diary_file(&path, &file).expect("second save replaces");
        let LoadedFile::Found(back) = load_diary_file(&path) else {
            unreachable!("the file was just written")
        };
        assert_eq!(*back, file);
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn test_load_diary_file_sets_a_damaged_or_foreign_file_aside() {
        for (name, bytes) in [
            ("cut", &b"{\"version\":1,\"day\":2"[..]),
            ("empty", &b""[..]),
        ] {
            let path = temp_path(name);
            fs::create_dir_all(path.parent().expect("folder")).expect("mkdir");
            fs::write(&path, bytes).expect("write");
            assert!(matches!(load_diary_file(&path), LoadedFile::Damaged(_)));
            assert!(!path.exists() && path.with_extension("json.bad").exists());
            assert!(matches!(load_diary_file(&path), LoadedFile::Missing));
        }
        let path = temp_path("version");
        let mut file = Journal::new(1).to_file();
        file.version = DIARY_FILE_VERSION + 1;
        save_diary_file(&path, &file).expect("save");
        assert!(matches!(load_diary_file(&path), LoadedFile::Damaged(_)));
    }

    #[test]
    fn test_save_diary_file_reports_a_folder_it_cannot_make() {
        let path = temp_path("blocked");
        let root = path.parent().and_then(Path::parent).expect("root");
        fs::create_dir_all(root).expect("mkdir");
        fs::write(root.join("state"), b"a file, not a folder").expect("write");
        assert!(save_diary_file(&path, &Journal::new(1).to_file()).is_err());
    }

    /// A one-connection-per-request database double. It answers 400 to a
    /// request whose body contains `bad`, 204 to every other.
    fn database(bad: &'static str) -> tickvault_common::config::QuestDbConfig {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                std::thread::spawn(move || {
                    let mut seen: Vec<u8> = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    loop {
                        // One whole request: headers, then content-length.
                        let head = loop {
                            if let Some(at) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                                break at + 4;
                            }
                            match s.read(&mut chunk) {
                                Ok(0) | Err(_) => return,
                                Ok(n) => seen.extend_from_slice(&chunk[..n]),
                            }
                        };
                        let headers = String::from_utf8_lossy(&seen[..head]).to_lowercase();
                        let len = headers
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        while seen.len() < head + len {
                            match s.read(&mut chunk) {
                                Ok(0) | Err(_) => return,
                                Ok(n) => seen.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let body = String::from_utf8_lossy(&seen[head..head + len]).into_owned();
                        seen.drain(..head + len);
                        let reply: &[u8] = if body.contains(bad) {
                            b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n"
                        } else {
                            b"HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n"
                        };
                        if s.write_all(reply).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        tickvault_common::config::QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: port,
            pg_port: 1,
            ilp_port: 1,
        }
    }

    fn day_rows(
        names: &[&str],
    ) -> VecDeque<tickvault_storage::strategy_diary_persistence::StrategyTradeRow> {
        use tickvault_storage::strategy_diary_persistence::{StrategyTradeRow, TradeState};
        names
            .iter()
            .map(|n| StrategyTradeRow::blank(TradeState::DayEnd, 1_798_000_000_000_000_000, n, 1))
            .collect()
    }

    #[test]
    fn test_send_rows_saves_every_row_when_the_database_accepts() {
        let mut w = StrategyDiaryWriter::new(&database("nothing_is_bad"));
        let mut rows = day_rows(&["a", "b", "c"]);
        let sent = send_rows(&mut w, &mut rows, |w, r| w.append_trade(r));
        assert_eq!((sent.landed, sent.refused.len(), rows.len()), (3, 0, 0));
        assert!(sent.failure.is_none());
    }

    #[test]
    fn test_send_rows_gives_up_only_the_bad_row() {
        let mut w = StrategyDiaryWriter::new(&database("poison"));
        let mut rows = day_rows(&["a", "poison", "b", "c"]);
        let sent = send_rows(&mut w, &mut rows, |w, r| w.append_trade(r));
        assert_eq!(sent.landed, 3);
        assert_eq!(sent.refused.len(), 1);
        assert_eq!(sent.refused[0].recipe, "poison");
        assert!(rows.is_empty());
    }

    #[test]
    fn test_send_rows_keeps_every_row_when_the_database_is_away() {
        let mut w = StrategyDiaryWriter::for_test();
        let mut rows = day_rows(&["a", "b", "c", "d"]);
        let sent = send_rows(&mut w, &mut rows, |w, r| w.append_trade(r));
        assert_eq!((sent.landed, sent.refused.len(), rows.len()), (0, 0, 4));
        assert!(sent.failure.is_some());
        let mut none: VecDeque<tickvault_storage::strategy_diary_persistence::StrategyTradeRow> =
            VecDeque::new();
        assert!(
            send_rows(&mut w, &mut none, |w, r| w.append_trade(r))
                .failure
                .is_none()
        );
    }
}
