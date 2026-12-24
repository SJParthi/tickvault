//! `tv-raw-unpack <in.wal.gz> <out.wal>`: one raw recording from the cold
//! bucket's `raw-frames/`, packed or plain, back to the exact bytes that were
//! recorded (owner Quote 68 step 4). The replay and the day repair do this by
//! themselves; this is for a person or another program holding a downloaded
//! file. It reads one file and writes one NEW file, never over an existing
//! one, and only after everything checked. Format:
//! `docs/architecture/raw-frame-pack-format.md`.
//!
//! Prints the bytes written and their SHA-256, which must equal the object's
//! `raw-len` and `raw-sha256` metadata. Exit 0 on success, 1 when the file
//! could not be unpacked, 2 on a wrong command line.
#![cfg_attr(not(test), deny(unsafe_code))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]
#![deny(unused_must_use)]

use std::io::Write as _;
use std::path::Path;

/// The exit code and the one line to print.
fn run(args: &[String]) -> (i32, String) {
    let [input, output] = args else {
        return (2, "usage: tv-raw-unpack <in.wal.gz> <out.wal>".to_owned());
    };
    let done = tickvault_storage::raw_frame_fetch::gunzip_to(Path::new(input), Path::new(output))
        .and_then(|bytes| {
            let sha256 = tickvault_storage::raw_frame_fetch::file_sha256_hex(Path::new(output))?;
            Ok(format!("{output}: {bytes} bytes, sha256 {sha256}"))
        });
    match done {
        Ok(line) => (0, line),
        Err(err) => (1, format!("could not unpack {input}: {err:#}")),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (code, line) = run(&args);
    let printed = if code == 0 {
        writeln!(std::io::stdout(), "{line}")
    } else {
        writeln!(std::io::stderr(), "{line}")
    };
    // A closed output must not hide the result: the exit code carries it.
    drop(printed);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_run_unpacks_once_and_never_over_an_existing_file() {
        let dir = std::env::temp_dir().join(format!("tv-raw-unpack-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).expect("dir");
        // gzip of the nine bytes "TVW4 torn", stored block, made by hand: a
        // plain recording, so no gzip crate is needed here.
        let raw = b"TVW4 torn";
        let mut gz = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff, 1, 9, 0, 0xf6, 0xff];
        gz.extend_from_slice(raw);
        gz.extend_from_slice(&crc32(raw).to_le_bytes());
        gz.extend_from_slice(&9u32.to_le_bytes());
        let input = dir.join("a.wal.gz");
        std::fs::write(&input, gz).expect("write");
        let output = dir.join("a.wal");
        let args = [&input, &output].map(|p| p.display().to_string());
        let (code, line) = run(&args);
        assert_eq!(code, 0, "{line}");
        assert!(line.contains("9 bytes, sha256 "), "{line}");
        assert_eq!(std::fs::read(&output).expect("read"), raw);
        let (code, line) = run(&args);
        assert_eq!(code, 1, "{line}");
        assert_eq!(std::fs::read(&output).expect("read"), raw, "untouched");
        assert_eq!(run(&args[..1]).0, 2);
        assert_eq!(run(&[]).0, 2);
        drop(std::fs::remove_dir_all(&dir));
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut c = u32::MAX;
        for b in bytes {
            c ^= u32::from(*b);
            for _ in 0..8 {
                c = if c & 1 == 1 {
                    (c >> 1) ^ 0xEDB8_8320
                } else {
                    c >> 1
                };
            }
        }
        !c
    }
}
