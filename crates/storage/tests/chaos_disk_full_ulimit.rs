//! T3.6 REAL — Disk-full chaos via `ulimit -f` subprocess.
//!
//! Literal disk-full testing without root: re-spawn this test binary
//! under a shell that has set `ulimit -f N` (file-size limit) and ignores
//! SIGXFSZ. Inside the child, each segment the `WsFrameSpill` writer thread
//! fills runs into the limit and `write(2)` answers EFBIG — an error the
//! writer must handle exactly like the ENOSPC of a full disk.
//!
//! CHANGED 2026-12-24 (audit, id 225): the child used to run with the default
//! SIGXFSZ action, which kills the process before `write(2)` returns, and the
//! parent accepted any non-zero exit whose (always empty) stderr showed no
//! panic. The writer's error path never ran, and a child that panicked passed.
//! The child must now survive, and its accounting must match the disk.
//!
//! # Why this approach
//!
//! Three alternatives were rejected:
//!   - **Root + loop device / tmpfs quota** — needs privileged CI,
//!     not portable across macOS-dev + Linux-CI.
//!   - **libc::setrlimit direct** — would add `libc` as a dev-dep on
//!     `tickvault-storage`, which requires Parthiban approval per
//!     CLAUDE.md. *(2026-10-12: `libc` is now a normal dependency of
//!     `tickvault-storage` for the `statvfs` free-space probe, deep audit
//!     DA-12; the `ulimit -f` path below is still the one used here.)*
//!   - **`/dev/full`** — a char device, not a filesystem; the WAL
//!     writer creates regular files under a directory, so the
//!     character device trick doesn't apply.
//!
//! The `ulimit -f` subprocess path is portable, uses only tools
//! every POSIX system already has, needs no new deps, and exercises
//! the same kernel code path a real ENOSPC / EFBIG would hit.
//!
//! # How the test is wired
//!
//! A single `#[test]` function detects via an env var whether it is
//! the parent (normal `cargo test` invocation) or the child
//! (re-spawned under ulimit). The child runs the actual chaos and
//! writes its observations to stdout; the parent spawns the child
//! via `sh -c 'trap "" XFSZ; ulimit -f N; exec <binary> --nocapture
//! --test-threads=1 --exact <test-name>'` (an ignored signal stays ignored
//! across `exec`), reads its output, replays the directory it wrote, and
//! asserts the observations.
//!
//! By staying inside ONE `#[test]` function we avoid the cargo-test
//! test-per-process complication and keep the subprocess invocation
//! syntactically identical across macOS and Linux.
//!
//! # What is asserted
//!
//! 1. The child exits 0: no panic, no signal, no abort.
//! 2. Frames were lost to the limit (the write error really happened) and
//!    more were kept than one segment can hold under it, so the writer
//!    opened new segments and went on after the error.
//! 3. `persisted_count()` equals the frames a replay of the directory
//!    returns, in order and intact: a frame lost to a failed write is never
//!    reported as persisted.
//!
//! The parent prints the child's output on failure so any panic or
//! assertion is visible in CI logs.
//!
//! # Skip conditions
//!
//! Skipped on:
//!   - Windows (`cfg!(windows)`) — `ulimit` is a POSIX-shell builtin.
//!   - Environments where `sh` is not on PATH.
//!   - Environments where the child process cannot be respawned via
//!     the current exe path (uncommon — covered by `env::current_exe`
//!     erroring).
//!
//! All skip paths log a note and return a passing assertion.

#![cfg(test)]

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Env-var name signalling the child-mode execution.
const CHAOS_MODE_ENV: &str = "TICKVAULT_CHAOS_DISK_FULL_MODE";

/// Env-var name carrying the WAL directory from the parent to the child.
const CHAOS_DIR_ENV: &str = "TICKVAULT_CHAOS_DISK_FULL_DIR";

/// File-size limit in blocks passed to `ulimit -f`. A block is 512 bytes in a
/// POSIX shell (dash) and 1,024 in bash, so this is 256 or 512 KiB: room for
/// the small state files `WsFrameSpill::new` writes, far below the frames sent.
const CHILD_FSIZE_BLOCKS: u32 = 512;
/// The largest a file can get under [`CHILD_FSIZE_BLOCKS`], bytes.
const CHILD_FSIZE_MAX_BYTES: usize = CHILD_FSIZE_BLOCKS as usize * 1_024;

/// Frames the child sends: about 6 MiB, a dozen files or more at the limit.
const CHILD_FRAMES: u32 = 6_000;
/// Bytes per frame.
const CHILD_FRAME_BYTES: usize = 1_024;
/// Longest the child waits for its writer to drain and exit.
const CHILD_SHUTDOWN_SECS: u64 = 30;

fn chaos_tmp(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let p = env::temp_dir().join(format!(
        "tv-wal-ulimit-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("create chaos temp dir"); // APPROVED: test
    p
}

/// Frame `index`: its number, then a filler byte that depends on it.
fn chaos_frame(index: u32) -> Vec<u8> {
    let mut frame = vec![(index & 0xff) as u8; CHILD_FRAME_BYTES];
    frame[..4].copy_from_slice(&index.to_le_bytes());
    frame
}

/// Child-mode chaos body, under `ulimit -f` with SIGXFSZ ignored: floods a
/// `WsFrameSpill`, stops it, and reports its counts on stdout. Everything
/// else is judged by the parent, which has no file-size limit.
fn run_child_chaos(dir: &Path) {
    use tickvault_storage::ws_frame_spill::{AppendOutcome, WsFrameSpill, WsType};

    // The state files `new` writes fit under the limit.
    let spill = WsFrameSpill::new(dir).expect("WsFrameSpill::new under the limit"); // APPROVED: test
    let mut spilled = 0u64;
    for index in 0..CHILD_FRAMES {
        match spill.append(WsType::LiveFeed, chaos_frame(index)) {
            AppendOutcome::Spilled => spilled += 1,
            AppendOutcome::Dropped => {}
        }
    }
    let left = spill.shutdown(Duration::from_secs(CHILD_SHUTDOWN_SECS));
    // libtest prints "test <name> ... " without a newline first.
    println!();
    println!("CHILD_STAT spilled={spilled}");
    println!("CHILD_STAT left_at_shutdown={left}");
    println!("CHILD_STAT persisted={}", spill.persisted_count());
    println!("CHILD_RESULT completed");
}

/// The value of `CHILD_STAT <name>=` in the child's output.
fn child_stat(stdout: &str, name: &str) -> Option<u64> {
    let prefix = format!("CHILD_STAT {name}=");
    stdout
        .lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .and_then(|v| v.trim().parse().ok())
}

/// Parent-mode test body: spawns the child under the limit, replays what it
/// left on disk, and asserts the observations (see the module docs).
#[test]
fn chaos_disk_full_via_ulimit_subprocess() {
    if env::var(CHAOS_MODE_ENV).is_ok() {
        // ── CHILD MODE ────────────────────────────────────────────
        let dir = env::var_os(CHAOS_DIR_ENV).expect("the parent passes the WAL directory"); // APPROVED: test
        run_child_chaos(Path::new(&dir));
        return;
    }

    // ── PARENT MODE ──────────────────────────────────────────────

    // Skip on Windows — `ulimit` is a POSIX-shell builtin.
    if cfg!(windows) {
        eprintln!("note: ulimit disk-full chaos skipped on Windows");
        return;
    }

    // Skip if `sh` is not on PATH (extremely unlikely on Linux/macOS
    // but guarded for portability).
    if which_sh().is_none() {
        eprintln!("note: /bin/sh not found — disk-full chaos skipped");
        return;
    }

    // CHANGED 2026-08-10 from a silent `return` to a hard failure.
    //
    // `env::current_exe()` failing is not a portability case — it means the
    // test harness itself is broken. Skipping made a broken harness
    // indistinguishable from a passing chaos test, and nextest swallows
    // `eprintln!`, so the "note" nobody saw was the only difference between
    // "disk-full survival proven" and "nothing ran".
    let current_exe = env::current_exe().expect(
        "env::current_exe() failed — the disk-full chaos test cannot respawn \
         itself. This is a broken harness, not a platform limitation: failing \
         loudly beats silently reporting that disk-full survival was proven.",
    );

    // Respawn self under `ulimit -f N`. `cargo test` passes the
    // test name on argv; use `--exact` + `--test-threads=1` so the
    // child runs ONLY this test and does not race other tests.
    let script = format!(
        "trap '' XFSZ; ulimit -f {blocks}; exec \"{exe}\" --nocapture --test-threads=1 \
         --exact chaos_disk_full_via_ulimit_subprocess",
        blocks = CHILD_FSIZE_BLOCKS,
        exe = current_exe.display(),
    );

    let dir = chaos_tmp("wal");
    let output = match Command::new("sh")
        .arg("-c")
        .arg(&script)
        .env(CHAOS_MODE_ENV, "1")
        .env(CHAOS_DIR_ENV, &dir)
        .output()
    {
        Ok(o) => o,
        Err(err) => {
            // CHANGED 2026-08-10 from a silent `return` to a hard failure, same
            // reasoning as the current_exe arm above: `sh` was already proven
            // present, so a spawn failure here is a broken environment, not an
            // unsupported platform. Skipping let a chaos test that never ran
            // report exactly like one that ran and passed.
            panic!(
                "failed to spawn the ulimit child ({err}) — the disk-full chaos \
                 test did NOT run. /bin/sh was already located, so this is a \
                 broken environment, not a platform gate."
            );
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    let said = format!("stdout:\n{stdout}\nstderr:\n{stderr}");
    // SIGXFSZ is ignored, so nothing but a defect ends the child early: a
    // panic, an abort or a signal all fail here.
    assert!(
        output.status.success(),
        "the child did not survive the full disk ({:?}).\n{said}",
        output.status
    );
    assert!(
        stdout.contains("CHILD_RESULT completed"),
        "the child exited 0 without finishing the chaos.\n{said}"
    );
    let stat =
        |name: &str| child_stat(&stdout, name).unwrap_or_else(|| panic!("no {name}.\n{said}"));
    let (spilled, persisted) = (stat("spilled"), stat("persisted"));
    assert_eq!(stat("left_at_shutdown"), 0, "{said}");

    // The write error happened, and it cost frames.
    assert!(
        persisted < spilled,
        "nothing was lost, so the limit was never hit: {persisted} of {spilled}.\n{said}"
    );
    // The writer went on in new segments after it.
    let one_file = (CHILD_FSIZE_MAX_BYTES / CHILD_FRAME_BYTES) as u64;
    assert!(
        persisted > one_file,
        "the writer stopped after its first full segment: {persisted} frames kept, one \
         segment holds at most {one_file}.\n{said}"
    );

    // What it calls persisted is what is on disk, in order and intact.
    let replayed = tickvault_storage::ws_frame_spill::replay_all(&dir).expect("replay_all"); // APPROVED: test
    assert_eq!(
        replayed.len() as u64,
        persisted,
        "persisted_count() must match the frames on disk.\n{said}"
    );
    let mut previous: Option<u32> = None;
    for frame in &replayed {
        let index = u32::from_le_bytes([
            frame.frame[0],
            frame.frame[1],
            frame.frame[2],
            frame.frame[3],
        ]);
        assert!(previous.is_none_or(|p| p < index), "out of order: {index}");
        assert_eq!(frame.frame, chaos_frame(index), "frame {index} is damaged");
        previous = Some(index);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn which_sh() -> Option<PathBuf> {
    let sh = PathBuf::from("/bin/sh");
    if sh.exists() {
        return Some(sh);
    }
    None
}
