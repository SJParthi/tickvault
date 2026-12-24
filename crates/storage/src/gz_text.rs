//! Reads one gzipped text file whole, with the SHA-256 of the file as stored.
//!
//! Used for NSE's daily contract file (`tickvault_app::price_bands`). O(bytes),
//! cold, on a blocking thread. A damaged or cut-short gzip is an error, never a
//! shorter text.

use std::io::Read as _;
use std::path::Path;

use anyhow::{Context as _, Result, ensure};
use sha2::Digest as _;

/// The text of a `.gz` file and what identified it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GzText {
    pub text: String,
    /// Lower-case hex of the stored (zipped) bytes.
    pub sha256: String,
}

/// Reads `path`. Refuses a file that would unzip past `max_text_bytes`.
///
/// # Errors
/// The file does not open, is not complete gzip, is not UTF-8, or is too big.
pub fn read_gz_text(path: &Path, max_text_bytes: u64) -> Result<GzText> {
    let stored = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let digest: [u8; 32] = sha2::Sha256::digest(&stored).into();
    let mut bytes = Vec::new();
    flate2::read::MultiGzDecoder::new(stored.as_slice())
        .take(max_text_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("unzip {}", path.display()))?;
    ensure!(
        u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= max_text_bytes,
        "{} unzips past {max_text_bytes} bytes",
        path.display()
    );
    let text =
        String::from_utf8(bytes).with_context(|| format!("{} is not UTF-8", path.display()))?;
    Ok(GzText {
        text,
        sha256: crate::s3_cold::hex_encode(&digest),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn gz(text: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(text).expect("zip");
        e.finish().expect("zip")
    }

    fn file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("tv-gz-text-{}-{name}", std::process::id()));
        std::fs::write(&p, bytes).expect("write");
        p
    }

    #[test]
    fn test_read_gz_text_round_trip_and_refusals() {
        let whole = gz(b"a,b\n1,2\n");
        let p = file("ok", &whole);
        let got = read_gz_text(&p, 1_000).expect("reads");
        assert_eq!(got.text, "a,b\n1,2\n");
        assert_eq!(got.sha256.len(), 64);
        assert!(read_gz_text(&p, 8).is_ok(), "exactly the limit");
        assert!(read_gz_text(&p, 7).is_err(), "one byte past it");
        let _ = std::fs::remove_file(&p);
        for (name, bytes) in [
            ("cut", &whole[..whole.len() - 4]),
            ("plain", b"a,b\n1,2\n".as_slice()),
            ("not-text", gz(&[0xff, 0xfe, 0x00]).as_slice()),
        ] {
            let p = file(name, bytes);
            assert!(read_gz_text(&p, 1_000).is_err(), "{name}");
            let _ = std::fs::remove_file(&p);
        }
        assert!(read_gz_text(Path::new("/nonexistent/x.gz"), 1).is_err());
    }
}
