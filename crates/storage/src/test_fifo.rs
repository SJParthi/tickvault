#![cfg(test)]
//! Cross-platform Unix FIFO creation helper for tests.
//!
//! Linux/non-Apple Unix keeps zero-`unsafe` `rustix::fs::mknodat`; Apple
//! platforms (`macOS`, `iOS`, etc.) deny unprivileged `mknodat(S_IFIFO)` with
//! `EPERM` and therefore call POSIX `libc::mkfifo` directly.

#[cfg(unix)]
pub(crate) fn create_fifo(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(not(target_vendor = "apple"))]
    {
        rustix::fs::mknodat(
            rustix::fs::CWD,
            path,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_bits_truncate(0o600),
            0,
        )
        .map_err(std::io::Error::from)
    }

    #[cfg(target_vendor = "apple")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
        // SAFETY: c_path is a valid NUL-terminated CString pointer for the duration of the syscall.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[cfg(unix)]
#[test]
fn test_create_fifo_creates_real_fifo_handles_eexist_and_rejects_interior_nul() {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::FileTypeExt as _;
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "tv-storage-test-fifo-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir temp dir");

    let fifo = dir.join("sample.fifo");
    create_fifo(&fifo).expect("create_fifo should succeed on fresh path");
    let meta = std::fs::symlink_metadata(&fifo).expect("stat created fifo");
    assert!(
        meta.file_type().is_fifo(),
        "created path must be a real FIFO"
    );

    let eexist = create_fifo(&fifo).expect_err("duplicate create_fifo must fail with EEXIST");
    assert_eq!(
        eexist.kind(),
        std::io::ErrorKind::AlreadyExists,
        "expected AlreadyExists on duplicate FIFO, got {eexist:?}"
    );

    let nul_path = dir.join(std::ffi::OsStr::from_bytes(b"bad\0name.fifo"));
    let nul_err = create_fifo(&nul_path).expect_err("interior NUL byte must be rejected");
    assert_eq!(
        nul_err.kind(),
        std::io::ErrorKind::InvalidInput,
        "expected InvalidInput on interior NUL byte, got {nul_err:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
